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
use specta::{datatype::DataType, Type, Types as SpectaTypes};

use crate::{
    context_header::{ContextHeaderError, FromContextHeader},
    Error, ProcedureMeta,
};

/// Internal error enum carried through a procedure's [`Layer`] chain so domain errors and
/// middleware errors remain strictly separated (`PROTOCOL.md` Option 3).
pub(crate) enum CallError<TError> {
    Domain(TError),
    Middleware(ResolverError),
    ContextHeader(ContextHeaderError),
}

impl<TError: Error> CallError<TError> {
    pub(crate) fn into_procedure_error(self) -> ProcedureError {
        match self {
            Self::Domain(err) => err.into_procedure_error(),
            Self::Middleware(err) => ProcedureError::Middleware(err),
            Self::ContextHeader(err) => ProcedureError::Middleware(
                ResolverError::from_value(err.message().to_string()).with_status(err.status()),
            ),
        }
    }
}

pub(crate) type CallHandler<TError, TCtx, TInput, TResult> = Arc<
    dyn Fn(
            TCtx,
            TInput,
            ProcedureMeta,
            ParsedContextHeaders,
        ) -> BoxFuture<'static, Result<TResult, CallError<TError>>>
        + Send
        + Sync
        + 'static,
>;

pub(crate) type MiddlewareErrorTypeFn =
    Box<dyn FnOnce(&mut SpectaTypes) -> Option<DataType> + 'static>;

/// Opaque success value returned by [`LayerNext::exec`] inside [`Layer::around`].
///
/// Only `rspc` can construct a [`LayerOutput`], guaranteeing type safety across arbitrary
/// query, mutation, and subscription return types.
pub struct LayerOutput {
    pub(crate) value: Box<dyn Any + Send>,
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
    pub(crate) inner: Box<dyn Any + Send>,
    kind: DownstreamErrorKind,
    status: u16,
}

impl DownstreamError {
    pub(crate) fn from_call_error<TError: Error + Send>(err: CallError<TError>) -> Self {
        let (kind, status) = match &err {
            CallError::Domain(_) => (DownstreamErrorKind::Domain, 422),
            CallError::Middleware(e) => (DownstreamErrorKind::Middleware, e.status()),
            CallError::ContextHeader(e) => (DownstreamErrorKind::ContextHeader, e.status()),
        };
        Self {
            inner: Box::new(err),
            kind,
            status,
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
    exec_fn: Box<
        dyn FnOnce(TNextCtx) -> BoxFuture<'static, Result<LayerOutput, DownstreamError>> + Send,
    >,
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

type LayerExecFn<TCtx, TNextCtx, THeader, TErr> = Arc<
    dyn Fn(
            TCtx,
            THeader,
            ProcedureMeta,
            LayerNext<TNextCtx>,
        ) -> BoxFuture<'static, Result<LayerOutput, LayerError<TErr>>>
        + Send
        + Sync
        + 'static,
>;

/// Typed, procedure-error-independent middleware layer with optional [`crate::ContextHeader`]
/// extraction and its own typed middleware error `TErr` (`PROTOCOL.md` Option 3).
///
/// Unlike [`crate::middleware::Middleware`], a [`Layer`] has a concrete return type independent
/// of procedure input, output, or domain error types — write `pub fn authed() -> Layer<Ctx,
/// AuthedCtx, AuthToken, AuthError>` once and attach it to any query, mutation, or subscription
/// via [`crate::ProcedureBuilder::with`].
pub struct Layer<TCtx, TNextCtx = TCtx, THeader: FromContextHeader = (), TErr: Error = Infallible> {
    pub(crate) setup: Vec<Box<dyn FnOnce(&mut State, ProcedureMeta) + 'static>>,
    pub(crate) exec: LayerExecFn<TCtx, TNextCtx, THeader, TErr>,
    phantom: PhantomData<fn(TCtx, THeader) -> Result<TNextCtx, TErr>>,
}

impl<TCtx, TNextCtx, THeader, TErr> fmt::Debug for Layer<TCtx, TNextCtx, THeader, TErr>
where
    THeader: FromContextHeader,
    TErr: Error,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Layer").finish()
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
        let func = Arc::new(func);
        Self {
            setup: Vec::new(),
            exec: Arc::new(move |ctx, client, _meta, next| {
                let func = Arc::clone(&func);
                Box::pin(async move {
                    let next_ctx = func(ctx, client).await.map_err(LayerError::Own)?;
                    next.exec(next_ctx).await.map_err(LayerError::Downstream)
                })
            }),
            phantom: PhantomData,
        }
    }

    /// Full wrapping form: observe `ProcedureMeta`, call `next.exec(next_ctx).await`, and pass
    /// through downstream errors via `?` or return `TErr`.
    pub fn around<F, Fut>(func: F) -> Self
    where
        F: Fn(TCtx, THeader, ProcedureMeta, LayerNext<TNextCtx>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<LayerOutput, LayerError<TErr>>> + Send + 'static,
    {
        let func = Arc::new(func);
        Self {
            setup: Vec::new(),
            exec: Arc::new(move |ctx, client, meta, next| {
                let func = Arc::clone(&func);
                Box::pin(async move { func(ctx, client, meta, next).await })
            }),
            phantom: PhantomData,
        }
    }

    /// Register a setup hook that runs when the router is built. Multiple calls chain in order.
    pub fn setup(mut self, func: impl FnOnce(&mut State, ProcedureMeta) + 'static) -> Self {
        self.setup.push(Box::new(func));
        self
    }

    pub(crate) fn register_error_type() -> MiddlewareErrorTypeFn {
        Box::new(|types: &mut SpectaTypes| {
            if TypeId::of::<TErr>() == TypeId::of::<Infallible>() {
                None
            } else {
                Some(<TErr as Type>::definition(types))
            }
        })
    }

    pub(crate) fn wrap<TError, TInput, TResult>(
        self,
        next: CallHandler<TError, TNextCtx, TInput, TResult>,
    ) -> CallHandler<TError, TCtx, TInput, TResult>
    where
        TError: Error + Send + 'static,
        TInput: Send + 'static,
        TResult: Send + 'static,
    {
        let exec = self.exec;
        Arc::new(move |ctx, input, meta, mut parsed_context_headers| {
            let exec = Arc::clone(&exec);
            let next = Arc::clone(&next);
            Box::pin(async move {
                let client = THeader::extract(&mut parsed_context_headers)
                    .map_err(CallError::ContextHeader)?;
                let meta_for_next = meta.clone();
                let layer_next = LayerNext {
                    exec_fn: Box::new(move |next_ctx| {
                        Box::pin(async move {
                            let value =
                                next(next_ctx, input, meta_for_next, parsed_context_headers)
                                    .await
                                    .map_err(DownstreamError::from_call_error)?;
                            Ok(LayerOutput {
                                value: Box::new(value),
                            })
                        })
                    }),
                };
                match exec(ctx, client, meta, layer_next).await {
                    Ok(LayerOutput { value }) => match value.downcast::<TResult>() {
                        Ok(res) => Ok(*res),
                        Err(_) => Err(CallError::Middleware(
                            ResolverError::from_value("layer output type mismatch")
                                .with_status(500),
                        )),
                    },
                    Err(LayerError::Own(err)) => {
                        Err(CallError::Middleware(into_middleware_resolver_error(err)))
                    }
                    Err(LayerError::Downstream(DownstreamError { inner, .. })) => {
                        match inner.downcast::<CallError<TError>>() {
                            Ok(call_err) => Err(*call_err),
                            Err(_) => Err(CallError::Middleware(
                                ResolverError::from_value("downstream error type mismatch")
                                    .with_status(500),
                            )),
                        }
                    }
                }
            })
        })
    }
}

fn into_middleware_resolver_error<E: Error>(err: E) -> ResolverError {
    let status = err.http_status();
    match err.into_procedure_error() {
        ProcedureError::Resolver(res) | ProcedureError::Middleware(res) => res.with_status(status),
        other => ResolverError::from_value(other.message().into_owned()).with_status(500),
    }
}
