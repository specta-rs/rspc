use std::future::Future;

use super::Layer;
use crate::{handler::Shape, ErasedProcedure, Failure, FromContextHeader};

#[diagnostic::on_unimplemented(
    message = "expected an async middleware function or a layer factory",
    note = "use async fn(ctx) or async fn(ctx, header) returning Result<NextContext, Error>",
    note = "pass the factory itself, e.g. `trace` or `|| require_role(\"admin\")`"
)]
pub trait RouterLayer<Args>: Shape<Args> {
    type Context: Send + 'static;
    type Next: Send + 'static;

    fn into_wrapper(self)
        -> impl Fn(ErasedProcedure<Self::Next>) -> ErasedProcedure<Self::Context>;
}

impl<C, N, H, E, F> RouterLayer<()> for F
where
    C: Send + 'static,
    N: Send + 'static,
    H: FromContextHeader,
    E: Failure + Send,
    F: Fn() -> Layer<C, N, H, E>,
{
    type Context = C;
    type Next = N;

    fn into_wrapper(self) -> impl Fn(ErasedProcedure<N>) -> ErasedProcedure<C> {
        // Each procedure needs its own FnOnce setup hooks.
        move |procedure| {
            let mut layer = self();
            let setup = std::mem::take(&mut layer.setup);
            procedure.wrap::<C, H, E>(layer.compile(), setup)
        }
    }
}

impl<C, N, E, F, Fut> RouterLayer<(C,)> for F
where
    C: Send + 'static,
    N: Send + 'static,
    E: Failure + Send,
    F: Fn(C) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<N, E>> + Send + 'static,
{
    type Context = C;
    type Next = N;

    fn into_wrapper(self) -> impl Fn(ErasedProcedure<N>) -> ErasedProcedure<C> {
        // Async functions have no setup hooks. Share the compiled layer across routes.
        let layer = Layer::map(move |ctx, ()| self(ctx)).compile();
        move |procedure| procedure.wrap::<C, (), E>(layer.clone(), Vec::new())
    }
}

impl<C, N, H, E, F, Fut> RouterLayer<(C, H)> for F
where
    C: Send + 'static,
    N: Send + 'static,
    H: FromContextHeader,
    E: Failure + Send,
    F: Fn(C, H) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<N, E>> + Send + 'static,
{
    type Context = C;
    type Next = N;

    fn into_wrapper(self) -> impl Fn(ErasedProcedure<N>) -> ErasedProcedure<C> {
        let layer = Layer::map(self).compile();
        move |procedure| procedure.wrap::<C, H, E>(layer.clone(), Vec::new())
    }
}

#[cfg(doctest)]
/// The next middleware must accept the previous context.
/// ```compile_fail
/// use rspc::Prefix;
/// async fn login(_: ()) -> Result<u32, String> { Ok(1) }
/// let _ = Prefix::new().then(login).then(login);
/// ```
///
/// Handlers and child routers must accept the final context.
/// ```compile_fail
/// use rspc::Prefix;
/// async fn login(_: ()) -> Result<u32, String> { Ok(1) }
/// async fn public(_: ()) -> Result<(), String> { Ok(()) }
/// let _ = Prefix::new().then(login).query("public", public);
/// ```
/// ```compile_fail
/// use rspc::Prefix;
/// async fn login(_: ()) -> Result<u32, String> { Ok(1) }
/// let _ = Prefix::new().then(login).nest("public", rspc::Router::<()>::new());
/// ```
///
/// Async middleware must return a sendable future yielding a `Result`
/// with a [crate::Error]. Only a context header may follow the context.
/// ```compile_fail
/// use rspc::Prefix;
/// async fn bare(ctx: u32) -> u32 { ctx }
/// let _ = Prefix::new().then(bare);
/// ```
/// ```compile_fail
/// use rspc::Prefix;
/// struct InvalidError;
/// async fn login(_: ()) -> Result<u32, InvalidError> { Ok(1) }
/// let _ = Prefix::new().then(login);
/// ```
/// ```compile_fail
/// use rspc::Prefix;
/// async fn login(_: (), id: u32) -> Result<u32, String> { Ok(id) }
/// let _ = Prefix::new().then(login);
/// ```
/// ```compile_fail
/// use rspc::Prefix;
/// async fn login(_: ()) -> Result<u32, String> {
///     let id = std::rc::Rc::new(1);
///     std::future::ready(()).await;
///     Ok(*id)
/// }
/// let _ = Prefix::new().then(login);
/// ```
struct MiddlewareTypeChecks;

#[cfg(doctest)]
/// Even a same-context layer would skip the already mounted handler.
/// ```compile_fail,E0599
/// use rspc::Prefix;
/// async fn trace(id: u32) -> Result<u32, String> { Ok(id) }
/// fn common() -> Prefix<u32> { Prefix::new().then(trace) }
/// let _ = common().query("read", trace).then(trace);
/// ```
///
/// Merging consumes the prefix even when the child is empty.
/// ```compile_fail,E0599
/// use rspc::{Prefix, Router};
/// async fn trace(id: u32) -> Result<u32, String> { Ok(id) }
/// let _ = Prefix::new().then(trace).merge(Router::new()).then(trace);
/// ```
///
/// Group setup and limiters belong to the router.
/// ```compile_fail,E0599
/// use rspc::Prefix;
/// let _ = Prefix::<()>::new().setup(|_| {});
/// ```
/// ```compile_fail,E0599
/// use rspc::Prefix;
/// let _ = Prefix::<()>::new().max_concurrent_mutations(Some(2));
/// ```
struct PrefixTypeChecks;
