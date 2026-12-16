use super::{CallHandler, Layer, LayerError, LayerOutput};
use crate::{Failure, ProcedureMeta};
use rspc_procedure::ParsedContextHeaders;
use std::{convert::Infallible, future::Future, sync::Arc};

/// Typed continuation for a [Transform]. Consumed on use.
pub struct Next<C, I, R, E = Infallible> {
    meta: ProcedureMeta,
    parsed: ParsedContextHeaders,
    handler: CallHandler<C, I, R>,
    marker: std::marker::PhantomData<fn() -> E>,
}

impl<C, I, R, E> Next<C, I, R, E> {
    pub fn meta(&self) -> ProcedureMeta {
        self.meta.clone()
    }
    pub async fn exec(self, ctx: C, input: I) -> Result<LayerOutput<R>, LayerError<E>> {
        (self.handler)(ctx, input, self.meta, self.parsed)
            .await
            .map_err(LayerError::Downstream)
    }
}

/// A [Layer] specialized to a procedure's external and internal input and output types.
pub type Transform<C, I, R, N = C, J = I, S = R, E = Infallible> =
    Layer<C, N, (), E, Typed<C, I, R, N, J, S>>;

type Wrap<C, I, R, N, J, S> = Box<dyn FnOnce(CallHandler<N, J, S>) -> CallHandler<C, I, R>>;

#[doc(hidden)]
pub struct Typed<C, I, R, N, J, S>(pub(crate) Wrap<C, I, R, N, J, S>);

impl<C, N: 'static> Layer<C, N> {
    /// Change the input or map the output while forwarding downstream errors unchanged.
    pub fn transform<I, R, J: 'static, S: 'static, F>(
        f: impl Fn(C, I, Next<N, J, S>) -> F + Send + Sync + 'static,
    ) -> Transform<C, I, R, N, J, S>
    where
        F: Future<Output = Result<LayerOutput<R>, LayerError<Infallible>>> + Send + 'static,
    {
        Self::try_transform(f)
    }
}

impl<C, N: 'static, E: Failure> Layer<C, N, (), E> {
    /// A typed transform that can also return its own middleware error.
    pub fn try_transform<I, R, J: 'static, S: 'static, F>(
        f: impl Fn(C, I, Next<N, J, S, E>) -> F + Send + Sync + 'static,
    ) -> Transform<C, I, R, N, J, S, E>
    where
        F: Future<Output = Result<LayerOutput<R>, LayerError<E>>> + Send + 'static,
    {
        Layer {
            setup: Vec::new(),
            phantom: Default::default(),
            exec: Typed(Box::new(move |handler| {
                Arc::new(move |ctx, input, meta, parsed| {
                    let fut = f(
                        ctx,
                        input,
                        Next {
                            meta,
                            parsed,
                            handler: handler.clone(),
                            marker: Default::default(),
                        },
                    );
                    Box::pin(async move { fut.await.map_err(LayerError::erase) })
                })
            })),
        }
    }
}

impl<C: Send + 'static, E: Failure + Send> Layer<C, C, (), E> {
    /// Check the input before calling the next layer. The resolver keeps its own error type.
    pub fn validate<I: Send + 'static, R: 'static>(
        check: impl Fn(&I) -> Result<(), E> + Send + Sync + 'static,
    ) -> Transform<C, I, R, C, I, R, E> {
        Self::try_transform(move |ctx, input, next| {
            let checked = check(&input).map_err(LayerError::Own);
            async move {
                checked?;
                next.exec(ctx, input).await
            }
        })
    }
}
