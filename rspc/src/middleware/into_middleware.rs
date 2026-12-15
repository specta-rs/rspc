use super::{error_type, Layer, Root, Transform};
use crate::{context_header::FromContextHeader, Error, Extension, ProcedureBuilder};
use std::{marker::PhantomData, sync::Arc};

pub trait IntoMiddleware<D, B, C, A, I, O, R> {
    type TNextCtx;
    type I;
    type R;

    fn build(
        self,
        this: ProcedureBuilder<D, B, C, A, I, O, R>,
    ) -> ProcedureBuilder<D, B, Self::TNextCtx, A, Self::I, O, Self::R>;
}

impl<
        D: 'static,
        B: 'static,
        C: Send + 'static,
        A: 'static,
        I: Send + 'static,
        O: 'static,
        R: Send + 'static,
        N: Send + 'static,
        H: FromContextHeader,
        E: Error + Send,
    > IntoMiddleware<D, B, C, A, I, O, R> for Layer<C, N, H, E>
{
    type TNextCtx = N;
    type I = I;
    type R = R;
    fn build(
        mut self,
        this: ProcedureBuilder<D, B, C, A, I, O, R>,
    ) -> ProcedureBuilder<D, B, N, A, I, O, R> {
        let mut hooks = std::mem::take(&mut self.setup);
        let layer = self.compile();
        ProcedureBuilder {
            build: Box::new(move |kind, setups, mut headers, mut errors, next| {
                hooks.extend(setups);
                if let Some(reg) = H::registration() {
                    headers.insert(0, reg);
                }
                errors.insert(0, error_type::<E>);
                let handler = Arc::new(move |ctx, input, meta, parsed| {
                    Root::Direct(ctx)
                        .wrap(layer.clone())
                        .call(&next, input, meta, parsed)
                });
                (this.build)(kind, hooks, headers, errors, handler)
            }),
            phantom: PhantomData,
        }
    }
}

impl<
        D: 'static,
        B: 'static,
        C: 'static,
        A: 'static,
        I: 'static,
        O: 'static,
        R: 'static,
        N: 'static,
        J: 'static,
        S: 'static,
        E: Error,
    > IntoMiddleware<D, B, C, A, I, O, R> for Transform<C, I, R, N, J, S, E>
{
    type TNextCtx = N;
    type I = J;
    type R = S;
    fn build(
        self,
        this: ProcedureBuilder<D, B, C, A, I, O, R>,
    ) -> ProcedureBuilder<D, B, N, A, J, O, S> {
        ProcedureBuilder {
            build: Box::new(move |kind, setups, headers, mut errors, next| {
                let mut hooks = self.setup;
                hooks.extend(setups);
                errors.insert(0, error_type::<E>);
                (this.build)(kind, hooks, headers, errors, (self.exec.0)(next))
            }),
            phantom: PhantomData,
        }
    }
}

impl<D: Error, B: 'static, C: 'static, A: 'static, I: 'static, O: 'static, R: 'static>
    IntoMiddleware<D, B, C, A, I, O, R> for Extension<C, A, O>
{
    type TNextCtx = C;
    type I = I;
    type R = R;
    fn build(
        self,
        this: ProcedureBuilder<D, B, C, A, I, O, R>,
    ) -> ProcedureBuilder<D, B, C, A, I, O, R> {
        ProcedureBuilder {
            build: Box::new(move |kind, setups, headers, errors, next| {
                let mut hooks = self.setup;
                hooks.extend(setups);
                (this.build)(kind, hooks, headers, errors, next)
            }),
            phantom: PhantomData,
        }
    }
}
