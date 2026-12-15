# Middleware

Use `Layer` on a procedure or wrap an entire group before mounting it.
A router wrapper takes a factory so each procedure gets its own setup hooks.
It wraps the procedures present at that point. Add public siblings on the
parent. Apply a wrapper last if it must cover the whole router.

```rust
use rspc::{middleware::Layer, Procedure, Router};

struct Request { user_id: Option<u32> }
struct User(u32);

fn signed_in() -> Layer<Request, User, (), String> {
    Layer::map(|ctx: Request, ()| async move {
        ctx.user_id.map(User).ok_or_else(|| "sign in first".to_owned())
    })
}

let account = Router::<User>::new()
    .procedure("id", Procedure::builder::<String>()
        .query(|user: User, _: ()| async move { Ok(user.0) }))
    .with(signed_in);

let (procedures, types) = Router::<Request>::new()
    .nest("account", account)
    .procedure("version", Procedure::builder::<String>()
        .query(|_, _: ()| async { Ok(3) }))
    .build().unwrap();
```

The parent supplies `Request`. The protected resolver can only run after
`signed_in` supplies `User`. A header-free layer works across transports.
For HTTP, replace the third type parameter with a `ContextHeader` or
`Option<Header>`. The generated bindings include inherited headers and
middleware errors on each affected procedure. Named factories keep their
identity after wrapping. Their references work in tests and invalidations
even when the parent and child have different context types.

## Ordering and lifetime

Router layers run from the outside in. On a procedure, the first registered
layer runs first. All declared headers are parsed before execution. Input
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
