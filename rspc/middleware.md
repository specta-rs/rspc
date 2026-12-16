# Middleware

## Reusing layers

Return [`Prefix<Request, User>`](crate::Prefix) from a function to reuse
middleware. It accepts a `Request` and supplies a `User` to the next layer
or handler. Use `Prefix<Request>` when the context stays the same.
Add layers with `.then` in request order.

```rust
use rspc::{Prefix, Router};

struct Request { user_id: Option<u32> }
struct User(u32);
struct Admin(u32);

async fn signed_in(ctx: Request) -> Result<User, String> {
    ctx.user_id.map(User).ok_or_else(|| "sign in first".to_owned())
}

async fn require_admin(user: User) -> Result<Admin, String> {
    if user.0 == 1 { Ok(Admin(user.0)) } else { Err("admin required".to_owned()) }
}

fn authed() -> Prefix<Request, User> {
    Prefix::new().then(signed_in)
}

fn admin() -> Prefix<Request, Admin> {
    authed().then(require_admin)
}

async fn me(user: User) -> Result<u32, String> { Ok(user.0) }
async fn audit(admin: Admin) -> Result<u32, String> { Ok(admin.0) }

fn billing() -> Router<User> {
    async fn invoices(_: User) -> Result<Vec<u32>, String> { Ok(vec![]) }
    Router::new().query("invoices", invoices)
}

fn users(include_billing: bool) -> Router<Request, User> {
    let mut group = authed().query("me", me);
    if include_billing {
        group = group.merge(billing());
    }
    group
}

let (procedures, types) = Router::new()
    .merge(users(true))
    .nest("admin", admin().query("audit", audit))
    .build().unwrap();
```

An async middleware function takes the current context and returns the
next context in a `Result`. Returning `Err` stops the request with a typed
middleware error. For HTTP, add a second argument implementing
[`crate::ContextHeader`] or use `Option<Header>` for an optional header.
Generated bindings include inherited headers and middleware errors.

For setup hooks or work around the handler, pass a function returning
a [`Layer`] to `.then`. Each procedure gets its own layer during registration.
To share runtime state, capture an `Arc` in a factory such as
`.then(move || rate_limit(limiter.clone()))`.

## From prefix to router

The first `.query`, `.mutation`, `.subscription`, `.register`, `.procedure`,
`.nest` or `.merge` returns a [`Router<Request, User>`](crate::Router).
Further registrations keep the same type, so both branches of `users`
can return the group. To start with no routes, use `authed().router()`.
A child such as `billing()` accepts the inner `User`. Mount the resulting
group on `Router::new()` to add public siblings that accept `Request`.
Handler and factory references still work in tests and invalidations
across context changes.

Configure setup and policies on the router. For example,
`authed().query("me", me).timeout(Some(limit))` sets a group default.
Use `.procedure("me", query(me).timeout(None))` to override one route.
Each group has its own `.setup(...)` hooks and `.max_concurrent_mutations(...)`
limit. Set them on the common parent to share them across groups.
A layer factory can still attach per-procedure setup.

### Migrating router functions

Change `Router::new().then(...)` to `Prefix::new().then(...)` and change
the return type of helpers that only compose middleware from `Router<C, I>`
to `Prefix<C, I>`. The two context types suffice regardless of chain depth.
Helpers that mount routes keep their `Router` return types. Move any group
options after the first registration or insert `.router()` before them.

Rust now reports `E0599` at a late `.then` instead of returning
`RouterBuildError::LateLayer` at build time. Even merging an empty child
ends the prefix. To wrap a completed group, use [`crate::Router::with`].
Its [`crate::LayeredRouter`] accepts further layers, policies and setup
hooks. Rust rejects further registrations on that group, even when the
layer preserves the context type.

## Ordering and lifetime

Each of these forms runs `a` before `b`.

| Where | In request order |
| --- | --- |
| Reusable prefix | `Prefix::new().then(a).then(b)` |
| Completed router | `router.with(b).with(a)` |
| Configured route | `query(get).with(b()).with(a())` |
| Procedure builder | `Procedure::builder().with(a()).with(b())` |

Prefixes and routers accept async functions and layer factories. A configured
route or procedure builder takes a layer value, such as `a()` or
`Layer::map(signed_in_with_header)`.

All declared headers are parsed before execution. Input
decoding completes before any async layer runs. Setup hooks run once at
build time with the final nested procedure name.

- `Layer::map` supplies the next context or returns a typed error.
- `Layer::around` observes metadata and awaits `next.exec(ctx)` once.
  Use `?` to preserve the original domain or middleware error.
- `Layer::validate` checks a borrowed input. Return `Result<(), E>` where
  `E: rspc::Error`. A rejection is a typed middleware error.
- `Layer::transform` can change context, input and output types. Use
  `Layer::try_transform` when the layer has its own error type.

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

Layer failures, including `rspc-validator` errors, now appear in
`middlewareError`. Resolver failures remain in `error`. Regenerate the
bindings and check client error handlers when upgrading.
