//! A route fixes the kind of an ordinary Rust function. Only mounting the
//! route needs a Send future. A reference never constructs the future.
use crate::{
    Call, Deps, ErasedProcedure, Failure, Invalidator, Procedure, ProcedureExt, ProcedureKind,
    ProcedureMeta, ProcedureRef, ResolverInput, ResolverOutput, Router, Single, State, Unary,
    middleware::{CallHandler, IntoMiddleware, LayerMeta},
    procedure::ErasedFreshness,
    reference::{MutationKind, QueryKind, SubscriptionKind},
};
use futures_util::{FutureExt, Stream};
use std::{
    any::TypeId, borrow::Cow, future::Future, marker::PhantomData, panic::Location, time::Duration,
};

#[diagnostic::on_unimplemented(
    message = "this result cannot be returned by this kind of procedure",
    note = "queries and mutations return Result<T, E>, subscriptions return Result<Stream<Item = Result<T, E>>, E>"
)]
pub trait Reply<K> {
    type Error: Failure;
    type Output: ResolverOutput<Self::Error>;
    const KIND: ProcedureKind;
    fn resolve(self) -> Result<Self::Output, Self::Error>;
}

impl<K: Unary, E: Failure, O: ResolverOutput<E, Cardinality = Single>> Reply<K> for Result<O, E> {
    type Error = E;
    type Output = O;
    const KIND: ProcedureKind = K::KIND;
    fn resolve(self) -> Self {
        self
    }
}

impl<E, O, S> Reply<SubscriptionKind> for Result<S, E>
where
    E: Failure,
    O: ResolverOutput<E, Cardinality = Single>,
    S: Stream<Item = Result<O, E>> + Send + 'static,
{
    type Error = E;
    type Output = crate::Stream<S>;
    const KIND: ProcedureKind = ProcedureKind::Subscription;
    fn resolve(self) -> Result<Self::Output, E> {
        self.map(crate::Stream)
    }
}

// Infer the argument list before checking the handler's bounds. This makes
// rustc report the actual input or output mismatch at registration.
pub trait Shape<M> {}
impl<H: Fn() -> F, F> Shape<()> for H {}
impl<C, H: Fn(C) -> F, F> Shape<(C,)> for H {}
impl<C, I, H: Fn(C, I) -> F, F> Shape<(C, I)> for H {}
impl<C, I, H: Fn(C, I, Invalidator) -> F, F> Shape<(C, I, Invalidator)> for H {}
impl<C, I, H: Fn(C, I, Deps) -> F, F> Shape<(C, I, Deps)> for H {}
impl<C, I, H: Fn(C, I, Deps, Invalidator) -> F, F> Shape<(C, I, Deps, Invalidator)> for H {}

#[diagnostic::on_unimplemented(
    message = "expected an async rspc handler",
    note = "take context first and optional input second; queries/mutations may take Deps and mutations may take a final Invalidator"
)]
pub trait Handler<K, M>: 'static {
    type Context: Send + 'static;
    type Input: ResolverInput;
    type Result: Reply<K>;
    type Fut: Future<Output = Self::Result>;
    const HINTS: bool = false;
    const HAS_DEPS: bool = false;
    fn invoke(&self, c: Self::Context, i: Self::Input, meta: ProcedureMeta) -> Self::Fut;
}

macro_rules! impl_handler {
    ($(bound = $k_bound:ident;)? marker = ($($marker:ty),+); input = $input:ty; hints = $hints:expr; deps = $deps:expr; | $self_:ident, $c:ident, $i:ident, $meta:ident | $body:expr) => {
        impl<K $(: $k_bound)?, C: Send + 'static, H: Fn($($marker),+) -> F + 'static, F: Future>
            Handler<K, ($($marker),+,)> for H
        where
            F::Output: Reply<K>,
        {
            type Context = C;
            type Input = $input;
            type Result = F::Output;
            type Fut = F;
            const HINTS: bool = $hints;
            const HAS_DEPS: bool = $deps;
            fn invoke(&self, $c: C, $i: $input, $meta: ProcedureMeta) -> F {
                let $self_ = self;
                $body
            }
        }
    };
}

impl_handler!(marker = (C); input = (); hints = false; deps = false; |f, c, _i, _m| f(c));
impl_handler!(bound = Unary; marker = (C, Deps); input = (); hints = false; deps = true; |f, c, _i, m| f(c, m.deps_or_detached()));

macro_rules! impl_handler_with_input {
    (kind = $k:ty; $(gen_k = $gk:ident $(: $kb:ident)?;)? marker = ($($marker:ty),+); hints = $hints:expr; deps = $deps:expr; | $f:ident, $c:ident, $i:ident, $m:ident | $body:expr) => {
        impl<$($gk $(: $kb)?,)? C: Send + 'static, I: ResolverInput, H: Fn($($marker),+) -> F + 'static, F: Future>
            Handler<$k, ($($marker),+)> for H
        where
            F::Output: Reply<$k>,
        {
            type Context = C;
            type Input = I;
            type Result = F::Output;
            type Fut = F;
            const HINTS: bool = $hints;
            const HAS_DEPS: bool = $deps;
            fn invoke(&self, $c: C, $i: I, $m: ProcedureMeta) -> F {
                let $f = self;
                $body
            }
        }
    };
}

macro_rules! impl_mutation_unit_handler {
    (marker = ($($marker:ty),+); hints = $hints:expr; deps = $deps:expr; | $f:ident, $c:ident, $m:ident | $body:expr) => {
        impl<C: Send + 'static, H: Fn($($marker),+) -> F + 'static, F: Future>
            Handler<MutationKind, ($($marker),+)> for H
        where
            F::Output: Reply<MutationKind>,
        {
            type Context = C;
            type Input = ();
            type Result = F::Output;
            type Fut = F;
            const HINTS: bool = $hints;
            const HAS_DEPS: bool = $deps;
            fn invoke(&self, $c: C, _: (), $m: ProcedureMeta) -> F {
                let $f = self;
                $body
            }
        }
    };
}

impl_handler_with_input!(kind = K; gen_k = K; marker = (C, I); hints = false; deps = false; |f, c, i, _m| f(c, i));
impl_handler_with_input!(kind = K; gen_k = K: Unary; marker = (C, I, Deps); hints = false; deps = true; |f, c, i, m| f(c, i, m.deps_or_detached()));
impl_mutation_unit_handler!(marker = (C, Invalidator); hints = true; deps = false; |f, c, m| f(c, Invalidator::new(m)));
impl_handler_with_input!(kind = MutationKind; marker = (C, I, Invalidator); hints = true; deps = false; |f, c, i, m| f(c, i, Invalidator::new(m)));
impl_mutation_unit_handler!(marker = (C, Deps, Invalidator); hints = true; deps = true; |f, c, m| { let d = m.deps_or_detached(); f(c, d, Invalidator::new(m)) });
impl_handler_with_input!(kind = MutationKind; marker = (C, I, Deps, Invalidator); hints = true; deps = true; |f, c, i, m| { let d = m.deps_or_detached(); f(c, i, d, Invalidator::new(m)) });

type Output<K, H, M> = <<H as Handler<K, M>>::Result as Reply<K>>::Output;
type ErrOf<K, H, M> = <<H as Handler<K, M>>::Result as Reply<K>>::Error;
type PublicError<K, H, M> = <ErrOf<K, H, M> as Failure>::Public;
type Item<K, H, M> = <Output<K, H, M> as ResolverOutput<ErrOf<K, H, M>>>::T;
type RouteRef<K, H, M> =
    ProcedureRef<K, <H as Handler<K, M>>::Input, Item<K, H, M>, PublicError<K, H, M>>;
type RouteCall<K, H, M> = Call<K, <H as Handler<K, M>>::Input, Item<K, H, M>, PublicError<K, H, M>>;
type Next<K, H, M, C> = CallHandler<C, <H as Handler<K, M>>::Input, Output<K, H, M>>;
type Wrap<K, H, M, C> = Box<
    dyn FnOnce(&mut LayerMeta, Next<K, H, M, <H as Handler<K, M>>::Context>) -> Next<K, H, M, C>,
>;

/// A handler paired with its operation kind and optional layers.
///
/// Use [query], [mutation] or [subscription] to configure a handler before
/// mounting it with [Router::procedure]. References use the same identity as
/// the corresponding [Router::query], [Router::mutation] or [Router::subscription].
///
/// ```
/// use rspc::{query, Router, middleware::Layer};
/// async fn get(_: (), id: u32) -> Result<u32, String> { Ok(id) }
/// let positive = Layer::validate(|id: &u32| {
///     if *id > 0 { Ok(()) } else { Err("invalid id".to_owned()) }
/// });
/// let router = Router::new().procedure("get", query(get).with(positive));
/// let call = query(get).at(42);
/// ```
///
/// Only mutations can request an invalidator.
/// ```compile_fail
/// async fn edit(_: (), changes: rspc::Invalidator) -> Result<(), String> { Ok(()) }
/// let _ = rspc::Router::new().query("edit", edit);
/// ```
///
/// Subscriptions must return a stream.
/// ```compile_fail
/// async fn get(_: ()) -> Result<u32, String> { Ok(1) }
/// let _ = rspc::Router::new().subscription("get", get);
/// ```
///
/// A typed mutation cannot be used as a query.
/// ```compile_fail
/// async fn save(_: (), id: u32) -> Result<(), String> { Ok(()) }
/// fn check(changes: rspc::Invalidator) {
///     let _ = changes.invalidate(rspc::mutation(save), 1);
/// }
/// ```
///
/// Queries cannot return a stream, even a one-item stream.
/// ```compile_fail
/// use futures_util::{stream, Stream};
/// async fn events(_: ()) -> Result<rspc::Stream<impl Stream<Item = Result<u32, String>>>, String> {
///     Ok(rspc::Stream(stream::iter([Ok(1)])))
/// }
/// let _ = rspc::Router::new().query("events", events);
/// ```
///
/// A transform that changes the public input needs its own factory.
/// ```compile_fail
/// use rspc::middleware::Transform;
/// async fn get(_: (), id: u32) -> Result<u32, String> { Ok(id) }
/// fn parse() -> Transform<(), String, u32, (), u32, u32> { todo!() }
/// let _ = rspc::query(get).with(parse());
/// ```
#[must_use]
pub struct Route<K, H: Handler<K, M>, M, C = <H as Handler<K, M>>::Context> {
    handler: H,
    // Compose layers at registration. The initial identity closure is zero-sized.
    wrap: Wrap<K, H, M, C>,
    policy: rspc_procedure::ProcedurePolicy,
    freshness: ErasedFreshness,
    families: Vec<(TypeId, &'static str, Location<'static>)>,
}

impl<K: 'static, H: Handler<K, M>, M, C: 'static> Route<K, H, M, C> {
    /// Refer to a named function without executing it or building a router.
    pub fn reference(&self) -> RouteRef<K, H, M> {
        ProcedureRef::named::<(K, H), H>()
    }

    /// Pair this reference with a checked input for [crate::TestCaller].
    pub fn at(&self, input: H::Input) -> RouteCall<K, H, M> {
        self.reference().at(input)
    }

    /// Wrap this route in an outer layer. Like [Router::with], the last layer
    /// runs first. Layers may change the context. To change public input or
    /// output, use a named [Procedure::builder] factory and [Router::register].
    pub fn with<B: Send + 'static, L>(self, layer: L) -> Route<K, H, M, B>
    where
        L: IntoMiddleware<
                B,
                H::Input,
                H::Input,
                Output<K, H, M>,
                Output<K, H, M>,
                TNextCtx = C,
                I = H::Input,
                R = Output<K, H, M>,
            > + 'static,
    {
        Route {
            handler: self.handler,
            wrap: Box::new(move |meta, next| {
                let inner = (self.wrap)(meta, next);
                layer.wrap(meta, inner)
            }),
            policy: self.policy,
            freshness: self.freshness,
            families: self.families,
        }
    }

    /// Register a setup hook for [`crate::RouterPlan::bind`] or [`Router::build`].
    pub fn setup(self, hook: impl FnOnce(&mut State, ProcedureMeta) + 'static) -> Self
    where
        C: Send,
    {
        self.with(crate::Extension::new().setup(hook))
    }

    /// Override the unary execution timeout.
    pub fn timeout(mut self, timeout: Option<Duration>) -> Self
    where
        K: Unary,
    {
        crate::procedure::check_timeout(timeout);
        self.policy.timeout = Some(timeout);
        self
    }

    /// Override the serialized response or event size limit.
    pub fn response_limit(mut self, limit: Option<usize>) -> Self {
        crate::procedure::check_response_limit(limit);
        self.policy.response_limit = Some(limit);
        self
    }

    /// Override the router's single-flight policy.
    pub fn single_flight(mut self, enabled: bool) -> Self
    where
        K: Unary,
    {
        self.policy.single_flight = Some(enabled);
        self
    }
}

impl<H: Handler<QueryKind, M>, M, C: 'static> Route<QueryKind, H, M, C> {
    crate::procedure::impl_query_freshness_methods!(freshness, H::Input, Output<QueryKind, H, M>);
}

impl<H: Handler<MutationKind, M>, M, C: 'static> Route<MutationKind, H, M, C> {
    crate::procedure::impl_mutation_freshness_methods!(freshness);

    /// Declare a query to invalidate on success. Checked by [Router::compile].
    #[track_caller]
    pub fn invalidates_all<Q: ProcedureTarget<QueryKind, N>, N>(mut self, query: Q) -> Self {
        let target = query.into_ref();
        self.families
            .push((target.id, target.name, *Location::caller()));
        self
    }

    /// Override supervision after a disconnect.
    pub fn supervise_mutations(mut self, enabled: bool) -> Self {
        self.policy.supervise_mutations = Some(enabled);
        self
    }

    /// Override the per-mutation concurrency limit.
    pub fn max_concurrent_mutations(mut self, limit: Option<usize>) -> Self {
        self.policy.max_concurrent_mutations = crate::procedure::mutation_limit(limit);
        self
    }
}

impl<K: 'static, H: Handler<K, M> + Send + Sync, M, C: Send + 'static> From<Route<K, H, M, C>>
    for ErasedProcedure<C>
where
    H::Fut: Send + 'static,
{
    #[track_caller]
    fn from(route: Route<K, H, M, C>) -> Self {
        let handler = route.handler;
        let mut layers = LayerMeta::default();
        let inner = crate::procedure::call_handler(move |ctx, input, meta| {
            handler
                .invoke(ctx, input, meta)
                .map(|result| result.resolve())
        });
        let wrapped = (route.wrap)(&mut layers, inner);
        let builder = Procedure::<C, H::Input, Output<K, H, M>>::builder::<ErrOf<K, H, M>>();
        let mut erased = (builder.build)(H::Result::KIND, layers, wrapped);
        erased.policy = route.policy;
        erased.freshness = route.freshness;
        erased.freshness.has_deps |= H::HAS_DEPS;
        erased.invalidates = H::HINTS || !route.families.is_empty();
        erased.families = route.families;
        // Captures and coerced fn pointers can share a type across different
        // values. They can still be mounted anonymously and called by path.
        if std::mem::size_of::<H>() == 0 {
            erased.factory = Some((TypeId::of::<(K, H)>(), *Location::caller()));
        }
        erased
    }
}

fn route<K, H: Handler<K, M>, M>(handler: H) -> Route<K, H, M> {
    Route {
        handler,
        wrap: Box::new(|_, next| next),
        policy: Default::default(),
        freshness: ErasedFreshness::default(),
        families: Vec::new(),
    }
}

/// Configure or reference a query handler. See [Route].
pub fn query<H: Handler<QueryKind, M>, M>(handler: H) -> Route<QueryKind, H, M> {
    route(handler)
}

/// Configure or reference a mutation handler. See [Route].
pub fn mutation<H: Handler<MutationKind, M>, M>(handler: H) -> Route<MutationKind, H, M> {
    route(handler)
}

/// Configure or reference a subscription handler. See [Route].
pub fn subscription<H: Handler<SubscriptionKind, M>, M>(
    handler: H,
) -> Route<SubscriptionKind, H, M> {
    route(handler)
}

impl<C, I> Router<C, I>
where
    I: Send + 'static,
{
    /// Mount an async query with context and optional input. See [Route].
    #[track_caller]
    pub fn query<H, M>(self, key: impl Into<Cow<'static, str>>, handler: H) -> Self
    where
        H: Shape<M> + Handler<QueryKind, M, Context = I> + Send + Sync,
        H::Fut: Send + 'static,
    {
        self.procedure(key, query(handler))
    }

    /// Mount an async mutation with context and optional input. Only mutations may take an invalidator. See [Route].
    #[track_caller]
    pub fn mutation<H, M>(self, key: impl Into<Cow<'static, str>>, handler: H) -> Self
    where
        H: Shape<M> + Handler<MutationKind, M, Context = I> + Send + Sync,
        H::Fut: Send + 'static,
    {
        self.procedure(key, mutation(handler))
    }

    /// Mount an async subscription with context and optional input. The result must contain a stream. See [Route].
    #[track_caller]
    pub fn subscription<H, M>(self, key: impl Into<Cow<'static, str>>, handler: H) -> Self
    where
        H: Shape<M> + Handler<SubscriptionKind, M, Context = I> + Send + Sync,
        H::Fut: Send + 'static,
    {
        self.procedure(key, subscription(handler))
    }
}

/// A typed reference to a handler, route or named factory of kind `K`.
#[diagnostic::on_unimplemented(
    message = "expected a handler, route or factory of the requested procedure kind"
)]
pub trait ProcedureTarget<K, M> {
    type Input;
    type Output;
    type Error;
    fn into_ref(self) -> ProcedureRef<K, Self::Input, Self::Output, Self::Error>;
}

pub struct Raw<M>(PhantomData<M>);
impl<K: 'static, H: Handler<K, M>, M> ProcedureTarget<K, Raw<M>> for H {
    type Input = H::Input;
    type Output = Item<K, H, M>;
    type Error = PublicError<K, H, M>;
    fn into_ref(self) -> ProcedureRef<K, Self::Input, Self::Output, Self::Error> {
        ProcedureRef::named::<(K, H), H>()
    }
}

impl<K: 'static, H: Handler<K, M>, M, C: 'static> ProcedureTarget<K, ()> for Route<K, H, M, C> {
    type Input = H::Input;
    type Output = Item<K, H, M>;
    type Error = PublicError<K, H, M>;
    fn into_ref(self) -> ProcedureRef<K, Self::Input, Self::Output, Self::Error> {
        self.reference()
    }
}

impl<K, I, O, E> ProcedureTarget<K, ()> for ProcedureRef<K, I, O, E> {
    type Input = I;
    type Output = O;
    type Error = E;
    fn into_ref(self) -> Self {
        self
    }
}

pub enum Named {}

impl<K, H: ProcedureExt<Kind = K>> ProcedureTarget<K, Named> for H {
    type Input = H::Input;
    type Output = H::Output;
    type Error = H::Error;
    fn into_ref(self) -> ProcedureRef<K, H::Input, H::Output, H::Error> {
        self.reference()
    }
}
