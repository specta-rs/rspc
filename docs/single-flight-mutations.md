# Single-flight mutations in other systems

[The original invalidation research](invalidation-research.md) asks how to
identify visible data and decide who can read it. In rspc, the client knows
which results it wants, the write declares what changed, and each query
authorizes its own result. See the [execution design](execution-0.5.md) and
[HTTP contract](../PROTOCOL.md#single-flight-mutations) for the implementation.

## Who picks the reads?

- **SvelteKit** supports server-driven refreshes for known inputs. For a
  filtered list, the client can request specific instances with `.updates(...)`.
  Server code chooses which query families to accept with `requested(query, limit)`.
  The implementation binds validated arguments back to the original client
  payload and handles individual failures. This is the closest precedent for
  rspc's split between a Rust query family and client-owned filters. One
  difference matters. SvelteKit can fail a query for an unhandled request.
  For rspc, declining an optional read is normal and preserves the hint.
  [Remote functions](https://svelte.dev/docs/kit/remote-functions#Single-flight-mutations)
  · [Request body](https://github.com/sveltejs/kit/blob/7fc7ee18c372d10488760a63f760c02a056da574/packages/kit/src/runtime/server/remote-functions.js#L310-L312)
  · [Validation](https://github.com/sveltejs/kit/blob/7fc7ee18c372d10488760a63f760c02a056da574/packages/kit/src/runtime/app/server/remote/requested.js)
  · [Client application](https://github.com/sveltejs/kit/blob/7fc7ee18c372d10488760a63f760c02a056da574/packages/kit/src/runtime/client/remote-functions/shared.svelte.js#L138-L215)
- **Solid 2.0** separates transport from read selection. The server-function
  runtime supports several named collectors and consumers. Solid Router is
  one integration. It uses the current or redirect destination's route
  preloads to discover useful reads. This policy previously lived in
  [SolidStart](https://github.com/solidjs/solid-start/blob/bd18300ce2bc69aeab427378798443ed3125f94a/packages/start/src/fns/handler.ts#L468-L520).
  [Solid Router server integration](https://github.com/solidjs/solid-router/blob/7347290a64408d8abe1c4c12d35c74ce0625dd7a/README.md#server-integration)
  · [Solid 2.0 transport](#solid-20-as-a-transport-model)
- **React and Next.js** separate the callable server function from the
  framework's rendering work. Next.js can return the action result and
  refreshed UI in one response. Its cache policy still determines whether
  a read sees fresh data. rspc can return typed query values without owning
  a component tree.
  [React Server Functions](https://react.dev/reference/rsc/server-functions)
  · [Next.js mutations](https://nextjs.org/docs/app/getting-started/mutating-data)
  · [Immediate tag expiry](https://nextjs.org/docs/app/api-reference/functions/updateTag)
- **GraphQL and PostGraphile** let clients select fields on the mutation
  payload. GraphQL orders top-level mutation fields serially. PostGraphile
  goes further by exposing the query root on a mutation payload, so clients
  can request related reads explicitly. rspc already has named queries and
  can offer a smaller vocabulary than arbitrary selections.
  [GraphQL execution](https://spec.graphql.org/October2021/#sec-Normal-and-Serial-Execution)
  · [PostGraphile payload example](https://www.postgraphile.org/postgraphile/5/function-gallery/)
- **Netflix Falcor** distinguishes paths relative to an existing object
  (`extraPaths`) from paths relative to newly returned references (`refPaths`).
  This surfaces an important limit. A caller can request a filtered list before
  a create, but it usually cannot predict the new record's ID. Supporting
  reads relative to a mutation result would be a separate feature (see
  [advanced cache patterns](advanced-cache-patterns.md#1-create--navigate-with-zero-navigation-gets)
  for the recommended create → navigate recipes today).
  [Model.call](https://netflix.github.io/falcor/documentation/model.html)
- **Rails and Hotwire Turbo** can send several targeted HTML changes in a form
  response. The same operations can arrive later over a stream. This shows
  why a response carrying several updates doesn't require a persistent
  connection or a general subscription protocol.
  [Turbo Streams](https://turbo.hotwired.dev/handbook/streams)
  · [A similar technique in htmx](https://htmx.org/attributes/hx-swap-oob/)

## Solid 2.0 as a transport model

[Solid's server-function API](https://docs.solidjs.com/reference/solid-web/server-functions/single-flight/)
pairs `subscribeFlightData(source, consumer)` on the client with
`registerFlightDataSource(source, hook)` on the server. Each integration
can contribute data without changing the mutation's return type.

1. [The client](https://github.com/solidjs/solid/blob/ef969a3fe62079ec8b40de210d389584fb7be2bb/packages/web/server-functions/src/client.ts#L818-L839)
   advertises registered source IDs in `X-Single-Flight` for a non-read
   server call made inside an action. A POST alone is insufficient. Outside
   an action, explicit revalidation metadata can still trigger a refetch.
2. [The server](https://github.com/solidjs/solid/blob/ef969a3fe62079ec8b40de210d389584fb7be2bb/packages/web/server-functions/src/server.ts#L2265-L2291)
   gathers requested contributions into `{ value, data }`, with data keyed
   by source. A collector that throws loses only its own contribution.
   If none contributes, the ordinary response stands.
3. [The transport awaits consumers](https://github.com/solidjs/solid/blob/ef969a3fe62079ec8b40de210d389584fb7be2bb/packages/web/server-functions/src/client.ts#L930-L947)
   before returning the value. [Solid Router](https://github.com/solidjs/solid-router/blob/7347290a64408d8abe1c4c12d35c74ce0625dd7a/src/data/query.ts#L479-L539)
   invalidates matching entries, seeds returned values and revalidates the
   remainder. [Live queries](https://github.com/solidjs/solid-router/blob/7347290a64408d8abe1c4c12d35c74ce0625dd7a/README.md#livequery)
   rely on their streams.

For rspc, borrow this separation with one built-in kind of extra data,
typed query results. An adapter selects candidate inputs before the call
and reconciles the response before `mutate()` resolves. The transport
knows the procedure kind already. It needs no UI action scope, route
tree or cache-specific wire keys. Defer a general registry until a second
independent payload actually needs it.

Solid also [accounts for cookie changes made by the write](https://github.com/solidjs/solid/blob/ef969a3fe62079ec8b40de210d389584fb7be2bb/packages/web/server-functions/src/server.ts#L2338-L2353).
For example, after switching workspaces, replaying the incoming cookies
could return the previous workspace's data. Skip inline reads for identity
changes until both the post-write context and the destination cache
identity can be established.

## Similar outcomes, different guarantees

| Mechanism                                                                                                                                                                       | What the client gets                                                                                                                                                                                                | Implication for rspc                                                                                                                                                       |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [Relay](https://relay.dev/docs/tutorial/mutations-updates/) and [TanStack Query](https://tanstack.com/query/latest/docs/framework/react/guides/updates-from-mutation-responses) | Existing mutation data merged by record ID or written into a known cache entry                                                                                                                                      | Prefer a direct update when the write already returns the full authorized value. A changed record alone cannot determine membership in every filtered or paginated result. |
| [Apollo Client](https://www.apollographql.com/docs/react/data/mutations#refetching-queries)                                                                                     | `refetchQueries` selects reads to run after the mutation response                                                                                                                                                   | Useful fallback. Waiting for the reads still involves additional requests.                                                                                                 |
| [RFC 7240](https://www.rfc-editor.org/rfc/rfc7240.html#section-4.2) and [Google AIP-134](https://google.aip.dev/134)                                                            | A client can request a representation with `Prefer`, or an update RPC can return the resource by contract                                                                                                           | A good fit for a single edited object. Other projections may require independent reads.                                                                                    |
| [PostgreSQL RETURNING](https://www.postgresql.org/docs/current/dml-returning.html)                                                                                              | The modified rows without another database query                                                                                                                                                                    | Can supply mutation data. It doesn't execute an independent query's middleware or authorize its output.                                                                    |
| [ActualLab.Fusion (.NET)](https://fusion.actuallab.net/glossary)                                                                                                                | [Deferred invalidation](https://fusion.actuallab.net/PartO-IM) can run after commit. Changes propagate to computed values, which can be recomputed on demand.                                                       | Dependency discovery and deciding when to ship refreshed values are separate decisions.                                                                                    |
| [Convex](https://docs.convex.dev/understanding/overview) and [Meteor](https://docs.meteor.com/tutorials/methods/methods)                                                        | Coordinated subscription updates. Meteor also distinguishes the method result from the point at which the client's view has caught up.                                                                              | Specify when callbacks run. A single HTTP response cannot promise synchronization across clients.                                                                          |
| [React Router](https://reactrouter.com/explanation/race-conditions) and [Remix Single Fetch](https://v2.remix.run/docs/guides/single-fetch/)                                    | Multiple loaders can share a request. The [action handler](https://github.com/remix-run/react-router/blob/main/packages/react-router/lib/server-runtime/single-fetch.ts) skips revalidation in that action request. | Batching reads still leaves a second network trip if they start after the write response arrives.                                                                          |
| [Go singleflight](https://pkg.go.dev/golang.org/x/sync/singleflight)                                                                                                            | Concurrent callers share the result of identical work                                                                                                                                                               | Duplicate suppression alone gives no write-before-read ordering.                                                                                                           |

An optimistic update predicts the result before the server replies. SFM can
coexist with that prediction but should never overwrite a later optimistic
edit blindly. The other boundary is database consistency.
[Datomic](https://docs.datomic.com/client-tutorial/read.html) exposes a database
value after a transaction. In [PostgreSQL Read Committed](https://www.postgresql.org/docs/current/transaction-iso.html),
successive reads can see different commits. rspc can order procedure
execution. It cannot manufacture a shared snapshot, prevent replica lag or
force an application's external API to reflect a write immediately.

For example, the write can finish on the primary while a replica still
reports `done: false`. An immediate server read may hit that window more
often than a later client refetch. A cache with `staleTime: Infinity` would
then keep the old value indefinitely. Only opt in reads that can see the
write, for example by routing them to the primary. Keep lagging reads on
the ordinary path until the application provides an adequate consistency
policy. A later refetch alone offers no guarantee either.

## Why a mutation cannot supply the result

A `changes.set(get.at(id), updated_todo)` looks attractive for a mutation that already owns
the full detail. It is a permanent [non-goal](../NON-GOALS.md): every mutation would have to
know every query that shows its data, and the value would skip the query's authorization and
the tags it records.

What it would save is usually one database read, and a mutation can share that without
naming a query. Axum clones the root context for each inline read, so a cell inside it is
shared by one request and by nothing else:

```rust
#[derive(Clone)]
struct Ctx {
    db: Db,
    /// Loaded at most once per request.
    me: Arc<OnceLock<User>>,
}

async fn rename(ctx: Ctx, name: String) -> Result<(), AppError> {
    let user = ctx.db.rename(name).await?;
    let _ = ctx.me.set(user); // after the write, with what it stored
    Ok(())
}
```

The query reads through `ctx.me` and keeps its middleware, its projection and its tags. It never
learns that a mutation ran before it. Only the function that builds the root context may create the
cell. A [test](../integrations/axum/tests/credentials.rs) pins this.

## Writes that change credentials

Login, logout and organization switches must not get inline reads. The request that carried
the mutation has the old identity, so its reads would answer for the wrong user.

| When you know it                           | What to do                                             |
| ------------------------------------------ | ------------------------------------------------------ |
| Always, for this mutation                  | `.single_flight(false)` when you register it           |
| Only at run time, such as a token exchange | `deps.skip_single_flight()` in the handler             |
| The reply sets a cookie                    | Nothing. rspc sees `Set-Cookie` and skips inline reads |

In each case the reply keeps its `change`, so the client refetches with its new credentials.
Afterwards bind the new identity with `withContext`: its public ID starts a separate cache. Call
`queryClient.clear()` if identity travels only in a cookie, because then the keys are the same.

## When to refresh

A [todo mutation](../examples/invalidation/src/main.rs) can record hints
before changing state. Executing a read at that point risks reading old
data or waiting for the handler's own lock.
[SvelteKit also defers refresh execution](https://github.com/sveltejs/kit/blob/7fc7ee18c372d10488760a63f760c02a056da574/packages/kit/src/runtime/server/remote-functions.js#L425-L451).

[Next.js](https://nextjs.org/docs/app/guides/server-actions#sequential-dispatch-on-the-client)
queues actions per client. [React Router](https://reactrouter.com/explanation/race-conditions)
allows concurrent fetchers and discards stale revalidations. rspc should
preserve concurrent writes. A read embedded in a mutation has no separate
client-visible start time, so use ordinary invalidation when order is uncertain.
