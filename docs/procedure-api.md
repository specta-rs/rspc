# Declaring procedures in Rust

## Registration declares the operation kind

Use ordinary async functions. The router declares which calls clients can
cache, which are mutations and which deliver a stream. The same Rust function
can serve both unary roles. Its signature cannot tell rspc what side effects
it has. See the [working todo server](../examples/invalidation/src/main.rs).

```rust
use rspc::{Deps, Router, Tag};

#[derive(Tag)]
enum TodoTag {
    #[tag(all)]
    All,
    Id(u32),
}

async fn get(db: Db, id: u32, deps: Deps) -> Result<Todo, AppError> {
    deps.read(TodoTag::Id(id));
    db.find(id).await
}

async fn complete(db: Db, id: u32, deps: Deps) -> Result<Todo, AppError> {
    let todo = db.complete(id).await?;
    deps.write(TodoTag::Id(id));
    Ok(todo)
}

let router = Router::new()
    .query("get", get)
    .mutation("complete", complete)
    .subscription("updates", updates);
```

The context comes first. Omit the input for a unit request, as in
`async fn list(db: Db)` or `async fn clear(db: Db, deps: Deps)`.
Queries and mutations may take a trailing `Deps` parameter to record dynamic
freshness tags (`deps.read(...)` on queries, `deps.write(...)` /
`deps.evict(...)` on mutations). Queries and mutations return `Result<T, E>`.
A subscription returns `Result<impl Stream<Item = Result<T, E>>, E>`, or opts
into resumability by taking a trailing `LastEventId` and returning
`Result<impl Stream<Item = Result<Tracked<T>, E>>, E>`.

### Resumable subscriptions

Applications own replay storage, retention, and cursor expiry. A resumable
subscription takes a trailing `LastEventId` extractor and yields `Tracked<T>`
items (`Tracked::new(id, value)` for durable replayable items,
`Tracked::untracked(value)` for ephemeral items like typing indicators):

```rust
use rspc::{LastEventId, Router, Tracked};

async fn feed(
    db: Db,
    room: RoomId,
    last: LastEventId,
) -> Result<impl Stream<Item = Result<Tracked<FeedEvent>, FeedError>>, FeedError> {
    let after = match last.parse::<u64>() {
        Ok(None) => None,
        Ok(Some(seq)) if db.retains(room, seq) => Some(seq),
        _ => return Err(FeedError::CursorExpired),
    };
    Ok(db.stream_feed(room, after))
}

let router = Router::new().subscription("chat.feed", feed);
```

- Use `Procedure::builder().subscription_with_last_event_id(|ctx, input, last| ...)`
  when building routes explicitly. Middleware can read the validated cursor via
  `ProcedureMeta::last_event_id()`.
- Event IDs are opaque ASCII tokens (`1–1,024` bytes of `[A-Za-z0-9._~:+/=-]`).
  Exported bindings mark the route `resumable: true` while keeping `output: T`
  unwrapped on the wire (`id:` in SSE, `eventId` in Tauri IPC).
- In Rust tests, use `subscription(feed).at(room).last_event_id(seq)` with
  `TestCaller::collect` or `TestCaller::subscribe` to assert `Vec<Tracked<T>>`.
- In TypeScript, `lastEventId` and `onEventId` are type-gated to resumable
  subscriptions. `@rspc/tanstack-query` hooks (`useSubscription` /
  `createSubscription`) automatically send the last committed event ID on
  reconnect, and custom `reconnect` policies can return
  `{ delay: 0, lastEventId: null }` to recover from a `422` domain expiry error.

When callers need different fields, return a named struct for each view.
The [project example](../examples/projections) shows how to reuse a summary
in a detail response and skip reading notes for summary queries.

### Layers and policies

`.query("get", get)` is shorthand for `.procedure("get", query(get))`.
Use the longer form to configure middleware, policies, or static freshness tags.

```rust
use rspc::{mutation, query};

let router = Router::new()
    .procedure("get", query(get).with(positive()).with(require_user()).timeout(Some(limit)))
    .procedure("list", query(list).reads([TodoTag::All]))
    .procedure("complete", mutation(complete).writes([TodoTag::All]));
```

Each `.with` wraps the existing route, just like `Router::with`. Here
`require_user` runs first and can change the context. Only after it succeeds
does rspc decode the input for `positive` and `get`. The older
`Procedure::builder()` starts at the outermost layer, so its first declared
layer runs first. In both forms, context layers must run before typed
validators and transforms.

A layer that changes the public input or output needs a new identity.
Put that builder in a named zero-argument factory and use
`.register("read", read)`. Refer to the factory as `read` when testing or
invalidating the public input. Calling `.procedure("read", read())` mounts
only the anonymous result and loses the factory identity.

### Waiting for subscription setup in Axum

[Axum opens SSE](../PROTOCOL.md#6-subscription-responses-sse) once middleware
and the resolver accept the subscription. An expired token can return HTTP
401 and clear a cookie without triggering `onStarted`. The default
setup deadline is 15 seconds. To change it, configure the endpoint.

```rust
let app = rspc_axum::Endpoint::new(procedures, |()| ())
    .subscription_setup_timeout(std::time::Duration::from_secs(5))
    .mount("/rpc");
```

One cooperative deadline starts after admission and covers context extraction,
middleware (including work after `next.exec`) and the resolver future. Acquire
resources in that future. Work inside the returned stream starts with body
polling. Keepalives start only after setup, so keep setup within the proxy’s
response header timeout. Waiting for the first item during setup can deadlock a producer that
depends on the client seeing the headers.

- **Before opening**, middleware and resolver errors use the usual JSON
  envelopes and HTTP statuses. Timeout returns 504, shutdown returns 503,
  and a panic or oversized rejection returns a sanitized 500.
- **After opening**, HTTP status stays 200. The setup timer is gone. An
  error on any item, including the first, ends SSE with a single error frame.
  Shutdown sends a terminal `Unavailable` failure. Disconnect drops the
  pending setup or the live stream.

Drivers can await `ProcedureStream::setup()` before committing a response.
A rejection consumes the error and exhausts the stream. Drivers that call
`next()` directly receive a setup error as the first item. Low-level producers
can use `from_future_stream` or `from_future_stream_value` for separate setup.
Plain streams and single-value futures have no separate setup.

### Reusing middleware with short registrations

Return a [router with middleware](../rspc/middleware.md#reusing-layers)
from a function. Each call creates an independent group. Add middleware
in request order before mounting any procedures.

```rust
use rspc::Router;

fn authed() -> Router<Request, User> {
    Router::new()
        .then(trace)
        .then(signed_in)
}

fn admin() -> Router<Request, Admin> {
    authed().then(require_admin)
}

let router = Router::new()
    .merge(authed().query("me", me).mutation("update", update))
    .nest("admin", admin().query("users", users).timeout(Some(limit)));
```

The [Clerk example](../examples/auth-clerk/src/router.rs) uses a shared
sign-in layer for a query, mutation and subscription, then extends it for
organization membership.

### Freshness tags and testing

```rust
// Inside handlers taking `deps: Deps`:
deps.read(TodoTag::Id(id));
deps.write(TodoTag::Id(id));
deps.evict(TodoTag::Id(id));

// In Rust unit tests:
let todo = caller.query(db.clone(), get, id).await?;
let updated = caller.mutation_fresh(db.clone(), complete, id).await?;
let report = caller
    .verify_invalidation(db.clone(), query(get).at(id), mutation(complete).at(id))
    .await?;
assert!(!report.is_missed());
let items = caller.subscription(db, updates, ()).await?;
```

Declare static tags on routes with `.reads([...])`, `.writes([...])`, and
`.evicts([...])`, or record input-dependent tags dynamically through `Deps`.
Tag matching is hierarchical (`#[tag(all)]` matches any variant of the same
enum). Tags and ETags work without a change log. Only committed mutations
emit `change` metadata.

Set `.freshness(...)` on the root router. Each scope layer applies to the
procedures in its group, including nested groups; when multiple scope layers
apply, the innermost binding wins and outer extractors do not run.

| Root configuration                                           | Scope bindings per query or mutation |
| ------------------------------------------------------------ | ------------------------------------ |
| No `.freshness(...)`                                         | None allowed                         |
| `Freshness::stateless()`                                     | Zero or more (innermost wins)        |
| `Freshness::in_memory()` or `Freshness::with_changelog(log)` | At least one (innermost wins)        |

Subscriptions need no scope. If the context already contains verified
identity, use `.freshness_scope(|ctx| FreshnessScope::new(format!("org:{}", ctx.org_id)).ok())`
before registering routes. If middleware authenticates callers, bind the scope
[after authentication](../rspc/middleware.md). A shared partition uses
`.freshness_scope(|_| Some(FreshnessScope::shared()))`. Use
`.freshness_scope(|_| None)` on the root or a subgroup for routes that should
omit both scope and revision (an inner binding overrides an outer one). A query
marked `.unversioned()` can still carry a scope.

Calling `get(db, id, Deps::new()).await` directly bypasses middleware. The test
caller executes the mounted route and deserializes its output and error. Use
`query(get).at(id)` for a first-class call, for example with
`caller.call_with_headers`, `caller.verify_invalidation`, or
`caller.verify_invalidation_with_headers`. Use
`caller.query_fresh` and `caller.mutation_fresh` to inspect `QueryFreshness`
and `ChangeEvent` metadata. For a finite stream,
`caller.collect(db, subscription(updates).at(())).await?` collects the items.

### Testing live subscriptions

`subscribe` checks registration, `Last-Event-ID`, and context headers
immediately. The first poll runs context middleware, decodes typed input, and
executes setup. When testing a broadcast, drive the subscription until the
listener signals readiness before publishing. A Tokio test can bound the wait
for an item.

```rust
let mut sub = caller.subscribe(db, subscription(updates).at(()))?;
let first = tokio::time::timeout(std::time::Duration::from_secs(1), sub.next())
    .await?.transpose()?;
```

Timing out a pending `next()` leaves the handle open. `sub.collect_up_to(2).await?`
consumes the handle and stops after two more items, even if an error follows.
To keep reading, borrow the stream instead.

```rust
use futures_util::{StreamExt, TryStreamExt};

let pair: Vec<_> = (&mut sub).take(2).try_collect().await?;
let next = sub.next().await.transpose()?;
```

On a finite stream, `sub.collect::<Vec<_>>().await` preserves each result,
including a terminal error. `try_collect` returns the first error and discards
earlier items.

### Identity and migration

- `Router<C, User>` takes an incoming `C` and supplies `User` to handlers.
  `Router<C>` is shorthand for `Router<C, C>`. Replace explicit
  `Router<C, true>` annotations with `LayeredRouter<C>` for groups closed
  by `.with(...)`. Applying `.then(...)` after mounting a procedure causes
  `Router::compile` and `Router::build` to return `RouterBuildError::LateLayer`.
- A typed reference identifies a function item and its kind. Mounting only
  `.mutation("edit", edit)` leaves `query(edit)` unregistered. Each router
  resolves the final path after nesting and merging. Registering the same
  identity twice in one router fails at build time.
- Use named functions for references. Closures with stored captures and
  coerced function pointers can mount by path. Referencing them fails during
  code generation, which `cargo check` can miss. References never run the
  handler. Checking `Send` at mount allows mutually referring functions.
- The old string-based test methods are `query_by_key`, `mutation_by_key`
  and `subscription_by_key`. The explicit header methods still take paths.
- Use `#[derive(Tag)]` with `.reads(...)` / `.writes(...)` / `.evicts(...)` and
  `Deps` for cache invalidation and single-flight refresh matching.
- `ProcedureRef` and `Call` now take kind, input, emitted item and error.
  They keep their types across context changes. Generic helpers can use
  `ProcedureTarget<K, M>`. The old `Definition` trait is gone.
- Generic factory helpers that call `.reference()` can use `E: rspc::Error`
  for ordinary errors. To support `Fault<E>` too, use `E: rspc::Failure`
  and return `ProcedureRef<K, I, O, E::Public>`.
- Custom `ResolverOutput` implementations declare `type Cardinality = rspc::Single`
  or `rspc::Many`. The public item type is `ResolverOutput::T`. Protocol v3
  still checks the number of items a unary implementation actually produces.

## Generate an operation manifest

With the `typescript` feature, resolve the contract from the `Types` returned
by `router.build()`. The `specta-serde` feature alone suffices for Rust tooling.

```rust
let contract = types.operation_manifest()?;
rspc::Typescript::default().export_manifest_to("bindings.ts", &contract)?;
```

```ts
import { createClient, httpTransport } from "@rspc/client";

import { manifest } from "./bindings";

const client = createClient({
  transport: httpTransport({ url: "/rspc" }),
  manifest,
});
const todo = await client.get.query(42);
```

The generated value carries `Procedures` for inference. Its runtime data
matches `contract.runtime()`. Schema version 2 records paths as arrays
(a dot inside a segment stays literal), kinds, required and optional context
headers, static freshness read tags, pagination cursors, inline refresh
eligibility, and whether a mutation writes or evicts tags (`invalidates`).
Dynamic tags still come from the actual response (`fresh` / `change`). Cache
adapters opt into freshness reconciliation and automatic single-flight refresh
separately.

The client checks the artifact version at construction and checks paths,
kinds and required context before dispatch. It forwards only the operation's
declared context keys. Use `null` for an absent optional header. The version
is independent of the transport protocol. There is no schema exchange.
For type-only clients keep using `export_to` and `createClient<Procedures>`
with the existing `contextHeaders` or `rpc` exports when needed.

### Inspect the wire shapes

`contract.operations()` returns the public signatures in segment order.
Look up their named references in `contract.specta_types()`. This graph
retains recursion, generic arguments, numeric widths and map keys. Inputs
follow Serde deserialization. Results and both error channels follow
serialization. TypeScript integer settings affect only the exported copy.

These types describe declared shapes. The runtime descriptors do not
validate payloads or implement codecs. A custom Serde field codec without
a Specta override fails resolution. Treat fields marked
`specta:type_override` in the graph as unverified. For example, the
[TaggedFilter test](../rspc/tests/typescript.rs) declares a string input
that Serde rejects. Test custom declarations against real payloads.

The [Rust fixture](../rspc/tests/context_header.rs) generates the
[bindings and wire samples](../packages/client/test/operations.ts) used by
the client tests. To update them after an intentional contract change, run
`UPDATE_RSPC_MANIFEST_FIXTURE=1 cargo test -p rspc --features typescript --test context_header generated_manifest`.

## Why registration supplies the kind

A plain Rust function gives rspc its argument and result types. A unary
signature alone cannot tell a query from a mutation. Registration supplies
the missing information. References carry the kind too, so mounting a
function as a mutation never satisfies a query reference in tests.
The same function can be mounted once in each role.

### Earlier experiments

These are prototype spellings. Each let the router use a single
`.procedure("get", get)` entry point, at a cost to the handler or its callers.

| Where the kind lived | Example                                                       | Tradeoff                                                                                                                                        |
| -------------------- | ------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| Extra argument       | `async fn get(db: Db, id: u32, _: kind::Query)`               | Normal `Result` and `get.at(id)`, but direct calls need a marker.                                                                               |
| Input wrapper        | `async fn get(db: Db, Query(id): Query<u32>)`                 | Keeps two arguments. Direct calls wrap the input and unit handlers still need `_: Query`.                                                       |
| Opaque reply         | `async fn get(db: Db, id: u32) -> impl Query<Todo, AppError>` | The body can use `?`, but callers need `.await.result()?` to recover the concrete result.                                                       |
| Tagged future        | `fn get(db: Db, id: u32) -> impl Query<Todo, AppError>`       | Restores `.await?` at the cost of wrapping the body in `rpc(async move { … })`. Exposing only `IntoFuture` also complicates future combinators. |
| Attribute            | `#[rspc::query]`                                              | Generated a named factory, introduced a macro dependency and changed direct Rust calls.                                                         |

The opaque reply prototype implemented several kinds for an ordinary
`Result`. Inference rejected an ambiguous registration, but explicitly
selecting the query implementation let an invalidation point to a mutation
with the same function identity. That experiment motivated including the
kind in the identity. Checking `Send` only at mount also allows handlers
to refer to themselves or one another without a cycle in trait resolution.

### Type-changing adapters

Two prototypes gave a transformed query an external contract without a
named factory. One paired the function and adapter in
`query_via(fetch, parse_and_format)`. Every reference had to repeat the pair.
Another declared `Via<PublicInput, PublicOutput, LayerError>` in the reply and
required `.adapt(layer)` at registration. This caught a missing adapter and
a stale input type at compile time. Both experiments covered a single query
transform. A named factory supports stacked transforms and all three kinds
while keeping a single name for the public contract.
