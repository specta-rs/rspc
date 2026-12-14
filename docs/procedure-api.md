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
  targets the public query and only needs the same root context.
- Constructing a reference never builds or runs a procedure. Ordinary writes
  shouldn't need to allocate an invalidation queue.
- Keep the existing middleware, policies, diagnostics, source locations and
  generated bindings. Prefer stable Rust without requiring a macro.

## Candidate API

Keep explicit operation names on the router. Infer the kind of a named
handler from its signature and check it against the registration method.

```rust
async fn get(db: Db, id: u32) -> Result<Todo, AppError> {
    db.get(id).await
}

async fn complete(db: Db, id: u32, changes: Invalidator<Db>) -> Result<Todo, AppError> {
    changes.invalidate(get.at(id))?;
    db.complete(id).await
}

let router = Router::new()
    .query("get", get)
    .mutation("complete", complete);
```

This assumes `AppError: From<InvalidationError>`. Only a successful mutation
delivers hints. The procedure kind needs to be visible *where the reference
is made*. Two functions with the same signature have distinct identities,
but knowing their identities doesn't tell Rust which router method will
eventually receive them.

| Proposed handler parameters | Kind | Builder path |
| --- | --- | --- |
| `(Ctx, Input)` | Query | `.query(...)` |
| `(Ctx, Input, Invalidator<Ctx>)` | Mutation with hints | `.mutation_with_invalidation(...)` |
| `(Ctx, Input, _: Write)` | Mutation without hints | `.mutation(...)` |

**Open question:** Is an unused zero-sized `Write` argument worth preserving
the compile-time distinction? Requiring `Invalidator<Ctx>` for every mutation
would also distinguish writes, but today it creates a per-call queue even
if the handler ignores it. A regular mutation factory remains available.

Keep `.register()` for factories. With a single method inferring everything,
removing an unused third argument silently turned a write into a query in
the prototype. That changes the [HTTP methods](../PROTOCOL.md) it accepts.
With explicit `.mutation()`, the same edit fails at compile time.

When a handler needs middleware, replace it with a named factory returning
`Query<Db, u32, Todo, AppError>` and build the middleware chain inside it.
The proposed `.query("get", get)`, `get.at(id)` and `get.reference()` all stay
the same. Keep subscriptions as factories until the stream case is designed.

## Alternatives considered

| Approach | Benefit | Cost |
| --- | --- | --- |
| Router methods delegating to `.procedure()` | Short, discoverable, supports capturing closures | The handler alone has no registered identity for typed calls. |
| Free `query(get)` or `Query::new(get)` constructors | Shorten the builder and keep per-procedure policies | Still need a named factory to use typed references. |
| `query(get)` returning a zero-argument factory | Reuses the existing identity mechanism and supports `query(get).at(id)` | The caller can also write `query(complete)` for a two-argument mutation. The mistake can survive until lookup. |
| Two-argument handlers for both operations, with kind stored on the router | Keeps `get.at(id)` and avoids a marker | Needs an unknown kind and a runtime error when invalidating a mutation. |
| `#[rspc::query]` and `#[rspc::mutation]` | Could generate typed factories and attach middleware at the declaration | Adds macro tooling, compile cost and diagnostic work. No prototype yet. |

## Where to resume

The scratch prototype used a marker parameter on the sealed
[`ProcedureExt`](../rspc/src/reference.rs) trait. A default marker of `()`
kept existing factory bounds working. Distinct markers let Rust infer
implementations for two- and three-argument handlers without overlapping
blanket impls. [Router](../rspc/src/router.rs) methods constrained
`Definition::Kind` and shared registration internally. Each implementation
delegated to the [existing builder](../rspc/src/procedure/builder.rs).

Keep the function item's `TypeId` and zero-size check. A coerced function
pointer loses identity, and closures with captured values can share a type.
Keep `#[track_caller]` through construction so tooling reports the user's
registration site. A naive adapter closure reported the library instead.

The prototype passed 39 existing core tests and two additional tests in
a scratch checkout. Recreate these checks before implementing the API.

- Register nested handlers, call them through `TestCaller`, inspect exact
  hints, and check that `Write` leaves the queue absent.
- Register a middleware factory through the same typed router method. Check
  public input types, source locations and distinct same-signature handlers.
- Compile-fail wrong input, wrong registration kind, invalidating either
  mutation kind, removing the third argument and passing a function pointer.
- Compare generated bindings with today's API. Check errors for non-`Send`
  futures and inline closures. The overloaded prototype needed explicit
  closure parameter types in cases where a direct builder inferred them.

No handler API changes have landed as part of these notes.
