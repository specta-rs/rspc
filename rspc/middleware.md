# Middleware

## Reusing layers

A function returning `Router<Request, User>` creates a fresh router that
accepts a `Request` and supplies a `User` to each handler. Use `Router<Request>`
when the context stays the same. Add middleware with `.then` in request order.

```rust
use rspc::Router;

struct Request { user_id: Option<u32> }
struct User(u32);
struct Admin(u32);

async fn signed_in(ctx: Request) -> Result<User, String> {
    ctx.user_id.map(User).ok_or_else(|| "sign in first".to_owned())
}

async fn require_admin(user: User) -> Result<Admin, String> {
    if user.0 == 1 { Ok(Admin(user.0)) } else { Err("admin required".to_owned()) }
}

fn authed() -> Router<Request, User> {
    Router::new().then(signed_in)
}

fn admin() -> Router<Request, Admin> {
    authed().then(require_admin)
}

async fn me(user: User) -> Result<u32, String> { Ok(user.0) }
async fn audit(admin: Admin) -> Result<u32, String> { Ok(admin.0) }

let (procedures, types) = Router::new()
    .merge(authed().query("me", me))
    .nest("admin", admin().query("audit", audit))
    .build().unwrap();
```

An async middleware function takes the current context and returns the
next context in a `Result`. Returning `Err` stops the request with a typed
middleware error. To read a value the caller attaches to the call, such as a
session token, add a second argument implementing [`crate::CallContext`]. Use
`Option<C>` for an optional value and a tuple for several. Generated bindings
include inherited context and middleware errors.

For setup hooks or work around the handler, pass a function returning
a [`Layer`] to `.then`. Each procedure gets its own layer during registration.
To share runtime state, capture an `Arc` in a factory such as
`.then(move || rate_limit(limiter.clone()))`.

Each call to a router function creates its own group. Any `.setup(...)`
hook runs once per mounted group, and each group gets its own
`.max_concurrent_mutations(...)` limit. Set these on the common parent
to share them across groups.

Set group defaults such as `.timeout(Some(limit))` in the function or
on the returned router. To override one timeout, use
`.procedure("me", query(me).timeout(None))`. To protect an existing
`Router<User>`, use `authed().nest("billing", billing())` or
`authed().merge(billing())`. Handler and factory references still work
in tests across context changes. A module returning
`Router<Request, User>` can keep adding user handlers. To return a plain
`Router<Request>` with public siblings, use `Router::new().merge(group)`.

Call `.then` before mounting procedures. A late `.then` would skip existing
procedures, so [`crate::Router::compile`] and [`crate::Router::build`] report
[`crate::RouterBuildError::LateLayer`] with the route and both call sites.
To wrap a completed group, use [`crate::Router::with`]. Its
[`crate::LayeredRouter`] accepts further layers, policies and setup hooks.
Rust rejects further registrations on that group, even when the layer
preserves the context type.

## Ordering and lifetime

Each of these forms runs `a` before `b`.

| Where             | In request order                           |
| ----------------- | ------------------------------------------ |
| Reusable router   | `Router::new().then(a).then(b)`            |
| Completed router  | `router.with(b).with(a)`                   |
| Configured route  | `query(get).with(b()).with(a())`           |
| Procedure builder | `Procedure::builder().with(a()).with(b())` |

Router methods accept async functions and layer factories. A configured
route or procedure builder takes a layer value, such as `a()` or
`Layer::map(signed_in_with_token)`.

All declared context is parsed before execution. Put authentication in
`Layer::map`, `Layer::around`, or an async function passed to `.then`. Rejection
before `next.exec` skips typed input decoding entirely. An admitted request
with invalid input reaches surrounding layers as [`DownstreamErrorKind::BadInput`]
with status 400. Forward it with `?` to preserve the diagnostic.

Context layers must run before `validate`, `transform`, and `try_transform`.
The router rejects the opposite order at build time because a typed layer
needs decoded input and can return a result without continuing. Setup hooks
run once during [`crate::RouterPlan::bind`] or [`crate::Router::build`] with
the final nested procedure name.

- `Layer::map` supplies the next context or returns a typed error.
- `Layer::around` observes metadata and awaits `next.exec(ctx)` once.
  Use `?` to preserve the original domain or middleware error.
- `Layer::validate` checks a borrowed input. Return `Result<(), E>` where
  `E: rspc::Error`. A rejection is a typed middleware error.
- `Layer::transform` can change context, input and output types. Use
  `Layer::try_transform` when the layer has its own error type.

### Binding the freshness scope

Set [`crate::Router::freshness`] on the root router. With a change log, every
query and mutation needs at least one scope layer. With stateless freshness
that layer is optional. Subscriptions need no scope. The router rejects scope
layers without a root freshness configuration.

When multiple `freshness_scope` bindings apply to a procedure (for example a
root `.freshness_scope(|_| None)` fallback refined by `authed()` and then
`organization()`), the **innermost** binding wins and outer scope extractors
never run. Returning `None` explicitly leaves the call unscoped and suppresses
any inherited outer scope.

Use `router.freshness_scope(user_scope)` when the initial context already
contains the verified identity. If authentication supplies it, use
`router.then(login).freshness_scope(user_scope)` or place
`Layer::freshness_scope(user_scope)` after authentication in a procedure
builder. The extractor sees the context at that point in the chain. Versioned
queries read the change-log head after decoding and before the first typed
layer or handler. If a context middleware layer reads mutable application data
before the watermark is captured (or a typed transform serves a stale cache
hit), mark the query with `deps.unversioned()` unless your application
establishes snapshot consistency separately.

### Observing results

For unary calls, awaiting the continuation observes the resolver result
before serialization. For subscriptions it observes stream setup. The
stream can still fail later. Return `Ok(next.exec(ctx).await?.hold(guard))`
from an around layer to retain a permit or other RAII guard until the
stream ends, fails or is cancelled. A guard held locally while awaiting
setup also drops if that future is cancelled.

Use `LayerOutput::observe_stream` to follow the stream after setup.
Each observer's `enter` guard lives for one poll, including polls that return
`Pending`. Nested observers enter from the outside in. Successful items
and the final outcome are reported from the inside out. Observers see
the resolver's output before encoding. A transport's `CallObserver` can
report a later failure such as a frame exceeding the response limit.

```rust
use rspc::{CallOutcome, middleware::{Layer, StreamObserver}};

struct Count(u64);
impl StreamObserver for Count {
    fn on_item(&mut self) { self.0 += 1; }

    fn on_finish(&mut self, outcome: CallOutcome) {
        println!("{} items, {}", self.0, outcome.as_str());
    }
}

let layer = Layer::<()>::around(|ctx, _, meta, next| async move {
    let reply = next.exec(ctx).await?;
    Ok(if meta.kind() == rspc::ProcedureKind::Subscription {
        reply.observe_stream(Count(0))
    } else {
        reply
    })
});
```

## Migrating from Middleware

Replace `Middleware::new` with `Layer::transform`. A typed continuation
consumes itself and returns a `LayerOutput<T>`. Read it with `.value()`,
transform it with `.map(...)` to retain guards, or return
`LayerOutput::new(value)` for a cache hit. The `Transform` type alias
names a layer with specific input and output types.

```rust
use rspc::{middleware::Layer, Procedure};

let query = Procedure::<(), u32, String>::builder::<String>()
    .with(Layer::validate(|id: &u32| {
        if *id == 0 { Err("invalid id".to_owned()) } else { Ok(()) }
    }))
    .with(Layer::transform(|ctx, id: u32, next| async move {
        let reply = next.exec(ctx, u64::from(id)).await?;
        Ok(reply.map(|value: u64| value.to_string()))
    }))
    .query(|_, id: u64| async move { Ok(id) });
```

Layer failures, including errors from `Layer::validate`, now appear in
`middlewareError`. Resolver failures remain in `error`. Regenerate the
bindings and check client error handlers when upgrading.
