use super::{error_type, CallHandler, Layer, MiddlewareErrorTypeFn, Root, Transform};
use crate::{context_header::FromContextHeader, procedure::SetupHook, Error, Extension};
use rspc_procedure::RegisteredContextHeader;
use std::sync::Arc;

#[derive(Default)]
pub struct LayerMeta {
    pub(crate) setup: Vec<SetupHook>,
    pub(crate) headers: Vec<RegisteredContextHeader>,
    pub(crate) errors: Vec<MiddlewareErrorTypeFn>,
}

impl LayerMeta {
    // Wrappers are built from the resolver outwards. Keep hooks in declaration order.
    fn prepend(&mut self, mut hooks: Vec<SetupHook>) {
        hooks.append(&mut self.setup);
        self.setup = hooks;
    }
}

pub trait IntoMiddleware<C, A, I, O, R> {
    type TNextCtx;
    type I;
    type R;

    fn wrap(
        self,
        meta: &mut LayerMeta,
        next: CallHandler<Self::TNextCtx, Self::I, Self::R>,
    ) -> CallHandler<C, I, R>;
}

impl<C, A, I, O, R, N, H, E> IntoMiddleware<C, A, I, O, R> for Layer<C, N, H, E>
where
    C: Send + 'static,
    I: Send + 'static,
    R: Send + 'static,
    N: Send + 'static,
    H: FromContextHeader,
    E: Error + Send,
{
    type TNextCtx = N;
    type I = I;
    type R = R;

    fn wrap(mut self, meta: &mut LayerMeta, next: CallHandler<N, I, R>) -> CallHandler<C, I, R> {
        meta.prepend(std::mem::take(&mut self.setup));
        if let Some(header) = H::registration() {
            meta.headers.insert(0, header);
        }
        meta.errors.insert(0, error_type::<E>);
        let layer = self.compile();
        Arc::new(move |ctx, input, meta, parsed| {
            Root::Direct(ctx)
                .wrap(layer.clone())
                .call(&next, input, meta, parsed)
        })
    }
}

impl<C, A, I, O, R, N, J, S, E: Error> IntoMiddleware<C, A, I, O, R>
    for Transform<C, I, R, N, J, S, E>
{
    type TNextCtx = N;
    type I = J;
    type R = S;

    fn wrap(self, meta: &mut LayerMeta, next: CallHandler<N, J, S>) -> CallHandler<C, I, R> {
        meta.prepend(self.setup);
        meta.errors.insert(0, error_type::<E>);
        (self.exec.0)(next)
    }
}

impl<C, A, I, O, R> IntoMiddleware<C, A, I, O, R> for Extension<C, A, O> {
    type TNextCtx = C;
    type I = I;
    type R = R;

    fn wrap(self, meta: &mut LayerMeta, next: CallHandler<C, I, R>) -> CallHandler<C, I, R> {
        meta.prepend(self.setup);
        next
    }
}
