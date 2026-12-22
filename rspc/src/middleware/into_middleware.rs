use super::{
    Chain, Layer, MiddlewareErrorTypeFn, Transform, error_type,
    layer::{LayerExec, LayerRun},
};
use crate::{Extension, Failure, FromContextHeader, procedure::SetupHook};
use rspc_procedure::RegisteredContextHeader;

#[derive(Default)]
pub struct LayerMeta {
    pub(crate) scope_layers: usize,
    pub(crate) setup: Vec<SetupHook>,
    pub(crate) headers: Vec<RegisteredContextHeader>,
    pub(crate) errors: Vec<MiddlewareErrorTypeFn>,
}

impl LayerMeta {
    pub(crate) fn context<H: FromContextHeader, E: Failure, C, N>(
        &mut self,
        layer: &LayerExec<C, N, H, E>,
        setup: Vec<SetupHook>,
    ) {
        self.prepend(setup);
        if let Some(header) = H::registration() {
            self.headers.insert(0, header);
        }
        self.errors.insert(0, error_type::<E>);
        self.scope_layers += usize::from(layer.binds_scope());
    }

    // Wrappers are built from the resolver outwards. Keep hooks in declaration order.
    fn prepend(&mut self, hooks: Vec<SetupHook>) {
        self.setup.splice(..0, hooks);
    }
}

pub trait IntoMiddleware<C, A, I, O, R> {
    type TNextCtx;
    type I;
    type R;

    fn wrap(
        self,
        meta: &mut LayerMeta,
        next: Chain<Self::TNextCtx, Self::I, Self::R>,
    ) -> Chain<C, I, R>;
}

impl<C, A, I, O, R, N, H, E> IntoMiddleware<C, A, I, O, R> for Layer<C, N, H, E>
where
    C: Send + 'static,
    I: crate::ResolverInput,
    R: Send + 'static,
    N: Send + 'static,
    H: FromContextHeader,
    E: Failure + Send,
{
    type TNextCtx = N;
    type I = I;
    type R = R;

    fn wrap(self, meta: &mut LayerMeta, next: Chain<N, I, R>) -> Chain<C, I, R> {
        let suppressed = meta.scope_layers > 0 && self.exec.binds_scope();
        meta.context(&self.exec, self.setup);
        if matches!(next, Chain::InvalidOrder) {
            return Chain::InvalidOrder;
        }
        match self.exec.run {
            LayerRun::Scope { identity, .. } if suppressed => {
                Chain::Context(Box::new(move |root, input, meta, parsed| {
                    next.call(root.map(identity), input, meta, parsed)
                }))
            }
            run => {
                let layer = run.to_context_layer();
                Chain::Context(Box::new(move |root, input, meta, parsed| {
                    next.call(root.wrap(layer.clone()), input, meta, parsed)
                }))
            }
        }
    }
}

impl<C, A, I, O, R, N, J, S, E: Failure> IntoMiddleware<C, A, I, O, R>
    for Transform<C, I, R, N, J, S, E>
{
    type TNextCtx = N;
    type I = J;
    type R = S;

    fn wrap(self, meta: &mut LayerMeta, next: Chain<N, J, S>) -> Chain<C, I, R> {
        meta.prepend(self.setup);
        meta.errors.insert(0, error_type::<E>);
        match next {
            Chain::Typed(handler) => Chain::Typed((self.exec.0)(handler)),
            _ => Chain::InvalidOrder,
        }
    }
}

impl<C, A, I, O, R> IntoMiddleware<C, A, I, O, R> for Extension<C, A, O> {
    type TNextCtx = C;
    type I = I;
    type R = R;

    fn wrap(self, meta: &mut LayerMeta, next: Chain<C, I, R>) -> Chain<C, I, R> {
        meta.prepend(self.setup);
        next
    }
}
