# Design notes for declaring procedures in Rust

**Status: deferred.** The examples under “Candidate API” are proposals. The
[working todo server](../examples/invalidation/src/main.rs) uses the current API.

## What prompted this

The smallest useful example should let someone expose two ordinary async
functions, read a typed object from TypeScript and mutate it. Today this works
when `get` and `complete` are async handlers with concrete `Result` types.

```rust
let router = Router::new()
    .procedure("get", Procedure::builder().query(get))
    .procedure("complete", Procedure::builder().mutation(complete));
```

Rust infers the router context from the first argument and the error from
`Result<O, E>`. In a standalone example with an ignored context and only
`Ok(...)`, both can be ambiguous. That's why `Router::<()>` and
`Procedure::builder::<String>()` sometimes appear. The latter selects the
error type.

[PR #377](https://github.com/specta-rs/rspc/pull/377) added a second way to
declare procedures. A named zero-argument factory returns a `Query`,
`Mutation` or `Subscription`. Registering the factory itself lets other modules
use `get.at(id)` for testing and invalidation. An inline `.procedure(...)`
doesn't give the handler that identity.

## What must survive a shorter API

- References work across modules and resolve to the final path in each router
  after nesting and merging. Registering the same identity twice in one router
  is ambiguous. Separate factories can define intentional aliases.
- Rust checks the public input and operation kind. A query's middleware may
  change the input and context before its handler sees them. Invalidation
  targets the public query even across context-changing router layers.
- Constructing a reference never builds or runs a procedure. Ordinary writes
  shouldn't need to allocate an invalidation queue.
- Keep the existing middleware, policies, diagnostics, source locations and
  generated bindings. Prefer stable Rust without requiring a macro.

## Candidate API

A scratch prototype accepts named async functions through the same
`register` method as factories. Declare the kind once in the signature.
The proposed markers live in `rspc::kind` because `rspc::Query`,
`rspc::Mutation` and `rspc::Subscription` already name completed procedures.

```rust
use rspc::{kind::{Query, Mutation, Subscription}, Invalidator, ProcedureExt, Router};

async fn get(db: Db, id: u32, _: Query) -> Result<Todo, AppError> {
    db.get(id).await
}

async fn complete(db: Db, id: u32, changes: Invalidator<Db>) -> Result<Todo, AppError> {
    changes.invalidate(get.at(id))?;
    db.complete(id).await
}

async fn clear(db: Db, _: (), _: Mutation) -> Result<(), AppError> {
    db.clear().await
}

async fn updates(db: Db, id: u32, _: Subscription)
    -> Result<impl futures_util::Stream<Item = Result<Todo, AppError>>, AppError>
{
    db.updates(id).await
}

let router = Router::new()
    .register("get", get)
    .register("complete", complete)
    .register("clear", clear)
    .register("updates", updates);
```

This assumes `AppError: From<InvalidationError>`. An `Invalidator<Db>` in
the third position declares a mutation with hints. A plain `Mutation`
marker has zero size and leaves the invalidation queue absent. Removing
the third argument fails to compile. Inferring query from two arguments
would silently change a write into a read when someone removed an unused
argument. The kind also needs to be known at `get.at(id)`, where there is
no router to consult.

Keep factories for per-procedure layers and policies. A factory exposes
the public input and output types even if a transform changes the types
inside the handler. Both forms can share router layers.

### Output cardinality

The kind marker distinguishes reads from writes. Separately, the prototype
adds an associated `Cardinality` to `ResolverOutput`. Unary builders require
`Single` on the external output. Subscriptions require `Many` and expose the
item type. This catches `rspc::Stream` in a unary builder even when the
handler has no marker. Protocol v3 still checks the actual number of items
from custom output implementations.

Before shipping, migrate custom outputs such as Binario, the old streaming
examples and tests that deliberately violate unary cardinality. Keep those
protocol tests using a low-level malformed producer.

## Alternatives considered

| Approach | Benefit | Cost |
| --- | --- | --- |
| Router methods delegating to `.procedure()` | Short, discoverable, supports capturing closures | The handler alone has no registered identity for typed calls. |
| Free `query(get)` or `Query::new(get)` constructors | Shorten the builder and keep per-procedure policies | Still need a named factory to use typed references. |
| `query(get)` returning a zero-argument factory | Reuses the existing identity mechanism and supports `query(get).at(id)` | The caller can also write `query(complete)` for a two-argument mutation. The mistake can survive until lookup. |
| Two-argument handlers for both operations, with kind stored on the router | Keeps `get.at(id)` and avoids a marker | Needs an unknown kind and a runtime error when invalidating a mutation. |
| `#[rspc::query]` and `#[rspc::mutation]` | Could generate typed factories and attach middleware at the declaration | Adds macro tooling, compile cost and diagnostic work. No prototype yet. |

## Prototype results

The prototype uses a defaulted signature parameter on the sealed
`ProcedureExt` trait. Factories keep the default. Async functions select
an implementation by context, input and marker. Each delegates to the
existing builder. Keeping `#[track_caller]` on `build_definition` preserves
the registration site. The original function item's `TypeId` remains the
identity across routers.

Two prototype tests and eight existing reference tests passed. They covered
nested paths, distinct same-signature functions, testing and invalidation,
subscription collection and source locations. A query and its equivalent
factory generated identical TypeScript.

Thirteen invalid examples failed compilation, including a missing marker,
wrong input, invalidation of both mutation forms or a subscription, wrong
caller methods, stream/scalar mismatches, a non-`Send` future and a coerced
function pointer. Diagnostics still need work. Several failures reported
“expected a named rspc procedure factory” even for correctly named functions.
The handler API and cardinality changes remain experimental.
