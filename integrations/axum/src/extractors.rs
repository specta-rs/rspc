use axum::{extract::FromRequestParts, http::request::Parts};
use std::future::Future;

pub trait TCtxFunc<TCtx, TState, TMarker>: Clone + Send + Sync + 'static
where
    TState: Send + Sync,
    TCtx: Send + 'static,
{
    fn exec(&self, parts: Parts, state: &TState) -> impl Future<Output = Result<TCtx, ()>> + Send;
}

// Each suffix supplies one extractor arity. The tuple distinguishes the impls.
macro_rules! impl_fn {
    () => {};
    ($first:ident $(, $rest:ident)*) => {
        impl_fn!(@impl $first $(, $rest)*);
        impl_fn!($($rest),*);
    };
    (@impl $($ty:ident),+) => {
        impl<C, F, S, $($ty),+> TCtxFunc<C, S, ($($ty,)+)> for F
        where
            F: Fn($($ty),+) -> C + Clone + Send + Sync + 'static,
            S: Send + Sync,
            C: Send + 'static,
            $($ty: FromRequestParts<S> + Send,)+
        {
            #[allow(non_snake_case)]
            async fn exec(&self, mut parts: Parts, state: &S) -> Result<C, ()> {
                $(let $ty = $ty::from_request_parts(&mut parts, state).await.map_err(|_| ())?;)+
                Ok(self.clone()($($ty),+))
            }
        }
    };
}

impl_fn!(
    T1, T2, T3, T4, T5, T6, T7, T8, T9, T10, T11, T12, T13, T14, T15, T16
);
