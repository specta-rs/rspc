use std::{marker::PhantomData, sync::Arc};

use crate::{
    context_header::FromContextHeader,
    middleware::{CallError, CallHandler, Layer, Middleware, MiddlewareHandler},
    Error, Extension, ProcedureBuilder,
};

/// Type-state marker indicating [`Layer`] middleware (with independent errors / context header)
/// may still be attached before any legacy [`Middleware`].
pub struct LayersOpen;

/// Type-state marker indicating a legacy [`Middleware`] has been attached.
pub struct LegacyActive;

pub trait IntoMiddleware<
    TError,
    TRootCtx,
    TCtx,
    TBaseInput,
    TInput,
    TBaseResult,
    TResult,
    TStage = LayersOpen,
>
{
    type TNextCtx;
    type I;
    type R;
    type NextStage;

    fn build(
        self,
        this: ProcedureBuilder<
            TError,
            TRootCtx,
            TCtx,
            TBaseInput,
            TInput,
            TBaseResult,
            TResult,
            TStage,
        >,
    ) -> ProcedureBuilder<
        TError,
        TRootCtx,
        Self::TNextCtx,
        TBaseInput,
        Self::I,
        TBaseResult,
        Self::R,
        Self::NextStage,
    >;
}

impl<TError, TRootCtx, TCtx, TNextCtx, TBaseInput, TInput, TBaseResult, TResult, THeader, TErr>
    IntoMiddleware<TError, TRootCtx, TCtx, TBaseInput, TInput, TBaseResult, TResult, LayersOpen>
    for Layer<TCtx, TNextCtx, THeader, TErr>
where
    TError: Error + Send + 'static,
    TRootCtx: Send + 'static,
    TCtx: Send + 'static,
    TNextCtx: Send + 'static,
    TBaseInput: 'static,
    TInput: Send + 'static,
    TBaseResult: 'static,
    TResult: Send + 'static,
    THeader: FromContextHeader,
    TErr: Error + Send + 'static,
{
    type TNextCtx = TNextCtx;
    type I = TInput;
    type R = TResult;
    type NextStage = LayersOpen;

    fn build(
        self,
        this: ProcedureBuilder<TError, TRootCtx, TCtx, TBaseInput, TInput, TBaseResult, TResult>,
    ) -> ProcedureBuilder<TError, TRootCtx, TNextCtx, TBaseInput, TInput, TBaseResult, TResult>
    {
        let mut layer = self;
        let mut all_setups = std::mem::take(&mut layer.setup);
        let context_header_reg = THeader::registration();
        let error_type_reg = Self::register_error_type();

        ProcedureBuilder {
            build: Box::new(
                move |ty, setups, mut context_headers, mut mw_errors, handler| {
                    all_setups.extend(setups);

                    if let Some(reg) = context_header_reg {
                        context_headers.insert(0, reg);
                    }
                    mw_errors.insert(0, error_type_reg);

                    let wrapped = layer.wrap(handler);
                    (this.build)(ty, all_setups, context_headers, mw_errors, wrapped)
                },
            ),
            phantom: PhantomData,
        }
    }
}

impl<TError, TRootCtx, TCtx, TInput, TResult, TNextCtx, TBaseInput, I, TBaseResult, R, TStage>
    IntoMiddleware<TError, TRootCtx, TCtx, TBaseInput, TInput, TBaseResult, TResult, TStage>
    for Middleware<TError, TCtx, TInput, TResult, TNextCtx, I, R>
where
    TError: Error + Send + 'static,
    TRootCtx: 'static,
    TNextCtx: Send + 'static,
    TCtx: Send + 'static,
    TInput: Send + 'static,
    TResult: Send + 'static,
    TBaseInput: 'static,
    I: Send + 'static,
    TBaseResult: 'static,
    R: Send + 'static,
    TStage: 'static,
{
    type TNextCtx = TNextCtx;
    type I = I;
    type R = R;
    type NextStage = LegacyActive;

    fn build(
        self,
        this: ProcedureBuilder<
            TError,
            TRootCtx,
            TCtx,
            TBaseInput,
            TInput,
            TBaseResult,
            TResult,
            TStage,
        >,
    ) -> ProcedureBuilder<TError, TRootCtx, TNextCtx, TBaseInput, I, TBaseResult, R, LegacyActive>
    {
        ProcedureBuilder {
            build: Box::new(move |ty, setups, context_headers, mw_errors, handler| {
                let mut all_setups = self.setup;
                all_setups.extend(setups);

                // Legacy `Middleware` operates strictly in `TError` (no inner `Layer`s after it,
                // enforced by `NextStage = LegacyActive`).
                let inner_legacy: MiddlewareHandler<TError, TNextCtx, I, R> =
                    Arc::new(move |ctx, input, meta| {
                        let handler = Arc::clone(&handler);
                        Box::pin(async move {
                            match handler(ctx, input, meta, Default::default()).await {
                                Ok(v) => Ok(v),
                                Err(CallError::Domain(e)) => Err(e),
                                Err(CallError::Middleware(_))
                                | Err(CallError::ContextHeader(_)) => {
                                    unreachable!(
                                        "Layer cannot be attached inside legacy Middleware"
                                    )
                                }
                            }
                        })
                    });

                let wrapped_legacy = (self.inner)(inner_legacy);
                let wrapped: CallHandler<TError, TCtx, TInput, TResult> =
                    Arc::new(move |ctx, input, meta, _parsed| {
                        let wrapped_legacy = Arc::clone(&wrapped_legacy);
                        Box::pin(async move {
                            wrapped_legacy(ctx, input, meta)
                                .await
                                .map_err(CallError::Domain)
                        })
                    });

                (this.build)(ty, all_setups, context_headers, mw_errors, wrapped)
            }),
            phantom: PhantomData,
        }
    }
}

impl<TError, TRootCtx, TCtx, TBaseInput, I, TBaseResult, R, TStage>
    IntoMiddleware<TError, TRootCtx, TCtx, TBaseInput, I, TBaseResult, R, TStage>
    for Extension<TCtx, TBaseInput, TBaseResult>
where
    TError: Error,
    TRootCtx: 'static,
    TCtx: 'static,
    TBaseInput: 'static,
    I: 'static,
    TBaseResult: 'static,
    R: 'static,
    TStage: 'static,
{
    type TNextCtx = TCtx;
    type I = I;
    type R = R;
    type NextStage = TStage;

    fn build(
        self,
        this: ProcedureBuilder<TError, TRootCtx, TCtx, TBaseInput, I, TBaseResult, R, TStage>,
    ) -> ProcedureBuilder<TError, TRootCtx, TCtx, TBaseInput, I, TBaseResult, R, TStage> {
        ProcedureBuilder {
            build: Box::new(|ty, setups, context_headers, mw_errors, handler| {
                let mut all_setups = self.setup;
                all_setups.extend(setups);

                (this.build)(ty, all_setups, context_headers, mw_errors, handler)
            }),
            phantom: PhantomData,
        }
    }
}
