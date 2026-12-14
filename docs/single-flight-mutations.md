# Single-flight mutations for rspc

**Background research and earlier design.** Read the
[0.5 execution RFC](execution-0.5.md) for the current recommendation.
It supersedes the earlier public-only scope, per-mutation query lists,
vendor media type and callback API below. The baseline is
[#377](https://github.com/specta-rs/rspc/pull/377) and the previous HTTP protocol.

In the [todo example](../examples/invalidation), completing todo 1 invalidates
its detail and every filtered list. Today the client receives hints and makes
a second trip for the visible detail. A single-flight mutation (SFM) would
return that detail with the write. Todo 2 stays fresh. Both inactive lists
still become stale and refresh on their next read.

The useful unit of work is **one write followed by selected reads**.
If three active queries normally refetch in parallel, success turns four HTTP
requests into one and saves one sequential network round trip. The server
still runs three queries. A slow query can delay the write acknowledgement.
Measure time to both the acknowledgement and the refreshed view.

**Original proposal.** Keep Rust invalidation hints as the correctness path.
The client offers active inputs from selected query families. The server
refreshes only the ones the successful mutation invalidated and the endpoint
permits. The response carries every hint plus the successful reads. The
client skips refetching only the entries it safely updated. Start with
public, ordinary queries. Both sides opt in. Rust mutation handlers and
TypeScript mutation results stay the same.

[API sketch](#selection-and-api) · [Wire example](#transport-sketch)
· [Ordering](#cache-application-and-ordering) · [Tests](#what-to-prove-before-shipping)

## What other systems actually do

### Who picks the reads?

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
  reads relative to a mutation result would be a separate feature.
  [Model.call](https://netflix.github.io/falcor/documentation/model.html)
- **Rails and Hotwire Turbo** can send several targeted HTML changes in a form
  response. The same operations can arrive later over a stream. This shows
  why a response carrying several updates doesn't require a persistent
  connection or a general subscription protocol.
  [Turbo Streams](https://turbo.hotwired.dev/handbook/streams)
  · [A similar technique in htmx](https://htmx.org/attributes/hx-swap-oob/)

### Solid 2.0 as a transport model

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

### Similar outcomes, different guarantees

| Mechanism | What the client gets | Implication for rspc |
| --- | --- | --- |
| [Relay](https://relay.dev/docs/tutorial/mutations-updates/) and [TanStack Query](https://tanstack.com/query/latest/docs/framework/react/guides/updates-from-mutation-responses) | Existing mutation data merged by record ID or written into a known cache entry | Prefer a direct update when the write already returns the full authorized value. A changed record alone cannot determine membership in every filtered or paginated result. |
| [Apollo Client](https://www.apollographql.com/docs/react/data/mutations#refetching-queries) | `refetchQueries` selects reads to run after the mutation response | Useful fallback. Waiting for the reads still involves additional requests. |
| [RFC 7240](https://www.rfc-editor.org/rfc/rfc7240.html#section-4.2) and [Google AIP-134](https://google.aip.dev/134) | A client can request a representation with `Prefer`, or an update RPC can return the resource by contract | A good fit for a single edited object. Other projections may require independent reads. |
| [PostgreSQL RETURNING](https://www.postgresql.org/docs/current/dml-returning.html) | The modified rows without another database query | Can supply mutation data. It doesn't execute an independent query's middleware or authorize its output. |
| [ActualLab.Fusion (.NET)](https://fusion.actuallab.net/glossary) | [Deferred invalidation](https://fusion.actuallab.net/PartO-IM) can run after commit. Changes propagate to computed values, which can be recomputed on demand. | Dependency discovery and deciding when to ship refreshed values are separate decisions. |
| [Convex](https://docs.convex.dev/understanding/overview) and [Meteor](https://docs.meteor.com/tutorials/methods/methods) | Coordinated subscription updates. Meteor also distinguishes the method result from the point at which the client's view has caught up. | Specify when callbacks run. A single HTTP response cannot promise synchronization across clients. |
| [React Router](https://reactrouter.com/explanation/race-conditions) and [Remix Single Fetch](https://v2.remix.run/docs/guides/single-fetch/) | Multiple loaders can share a request. The [action handler](https://github.com/remix-run/react-router/blob/main/packages/react-router/lib/server-runtime/single-fetch.ts) skips revalidation in that action request. | Batching reads still leaves a second network trip if they start after the write response arrives. |
| [Go singleflight](https://pkg.go.dev/golang.org/x/sync/singleflight) | Concurrent callers share the result of identical work | Duplicate suppression alone gives no write-before-read ordering. |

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

### Should direct updates ship first?

A proposed `changes.set(get.at(id), updated_todo)` is attractive for a
mutation that already owns the full detail. It avoids both a second
network trip and a second database read. Rust can check the output type.
That check says nothing about whether the caller is allowed to see every
field, or whether the value reflects the query's middleware and projection.
Sharing the same root context type doesn't establish either property.

The current todo mutation returns `()`. A detail alone still leaves the
filtered lists unresolved. Prioritize executing requested reads through
their normal authorization path. Revisit direct updates independently for
cases where the write already returns exactly what the caller may cache.

## Selection and API

The remainder records the initial proposal for comparison with the
[revised design](execution-0.5.md#three-designs).

[Oscar's notes](invalidation-research.md) ask how to tell what is on screen
and who can read it. Those questions belong to different parties. The client
knows which results it wants. The write knows what changed. The read decides
whether this caller can see the new value.

**Enable SFM selectively.** The server should execute a read only when all
of the following hold.

1. The client requested this concrete path and input.
2. A successful write emitted an exact hint for that pair or a family hint
   for that path.
3. The endpoint permits this query, can construct an equivalent request
   context and has budget left.
4. The query accepts the input and authorizes the caller through its own
   pipeline.

Keep the existing Rust mutation as the source of invalidations.

```rust
changes.invalidate(get.at(id)).map_err(|e| e.to_string())?;
changes.invalidate_all(list.reference()).map_err(|e| e.to_string())?;
```

These lines can run **before** the state change, as they do in the
[todo mutation](../examples/invalidation/src/main.rs). Never start a read
at `invalidate()`. The handler may still hold the write lock or return an
error. [SvelteKit also defers refresh execution](https://github.com/sveltejs/kit/blob/7fc7ee18c372d10488760a63f760c02a056da574/packages/kit/src/runtime/server/remote-functions.js#L425-L451).

### What should the client send?

| Choice | Advantage | Cost |
| --- | --- | --- |
| Server refreshes every exact hint | No need to send query inputs again | Computes unused details and cannot enumerate a family of filters |
| Send every active query | Little application code | Sends unrelated inputs and pays for them on every mutation, even when none match |
| Explicit concrete reads | Simple for any client, bounded and predictable | Caller must know the relevant filter instances |
| Explicit query families with active inputs discovered locally | The UI already knows the filters. An inactive list costs no bytes | Requires an adapter to track eligible queries and a way to narrow large families |

Start with concrete reads on the wire. Let a cache adapter choose those reads
from a bounded set of opted-in families. An opt-in never changes which entries
become stale. If the selection is incomplete, normal invalidation still works.

The TanStack adapter could expose this choice on the mutation.

```ts
const { todos } = createTanstackQueryUtils(client);

const complete = useMutation(todos.complete.mutationOptions({
  singleFlight: [todos.get, todos.list],
}));

complete.mutate({ input: 1 });
```

These entries identify query families worth refreshing in this view. The
adapter needs a way to extract segmented paths from its own proxies.
Another option is an opt-in on each `queryOptions` call. That avoids listing
families on writes but sends every opted-in active input on unrelated writes.
Avoid a global `singleFlight: true` default.

For a plain TypeScript client, let a query create a typed descriptor without
fetching. A single callback receives the hints and optional results together.

```ts
await client.todos.complete.mutate(1, {
  singleFlight: [client.todos.get.request(1), client.todos.list.request(false)] as const,
  onReconcile(hints, [detail, open]) {
    // detail is Todo | undefined, open is Todo[] | undefined.
    // Apply safe values and invalidate every remaining match.
  },
});
```

In this sketch the client expands response indices into a tuple in request
order. Missing reads are `undefined`, leaving `null` available as query data.
Only query descriptors from the calling API qualify. A cache adapter uses
`onReconcile` instead of installing a second invalidation callback. Keep
the existing `onInvalidate` semantics for callers that use it. A transport
without SFM support can pass hints and an empty slot for each requested read.

### Transport sketch

Use an explicitly enabled, distinguishable POST format. One candidate is
a vendor JSON media type on the existing mutation URL.

```http
POST /rspc/todos.complete
Content-Type: application/vnd.rspc.sfm-v1+json

{
  "input": 1,
  "refresh": [
    { "path": ["todos", "get"], "input": 1 },
    { "path": ["todos", "list"], "input": false }
  ]
}
```

In this variation, the detail and open list are both active. The server
returns two results and keeps the full list of hints.

```json
{
  "type": "ok",
  "data": null,
  "invalidations": [
    { "path": ["todos", "get"], "input": 1 },
    { "path": ["todos", "list"] }
  ],
  "refreshed": [
    { "index": 0, "data": { "id": 1, "done": true } },
    { "index": 1, "data": [{ "id": 2, "done": false }] }
  ]
}
```

- The index points to an immutable request-local list. It keeps result
  correlation independent of Serde transformations, object key order and
  server execution order. An absent result differs from a successful
  `data: null`. Ignore unrequested, duplicate, malformed or uncovered results.
- Every requested read has an explicit input, including `null`. Only hints
  can omit the input to mean a whole family. Compare complete path segments
  and exact JSON values. Keep literal dots distinct from nesting. Skip
  ambiguous representations. Deduplicate identical reads before dispatch.
- The full hint list stays authoritative. The example's inactive completed
  list is still stale, even though its open sibling was refreshed. If only
  the detail were active, the client would omit the list request entirely.
- In [v1](../PROTOCOL.md), the POST body is the user's input and ENV-02 limits
  response fields. Never guess from object shape or rely on an
  `application/json` parameter. [The current parser](../crates/http/src/request.rs)
  ignores media type parameters and rejects a different media type with 415.
  A legacy server could ignore an optional header, accept the entire
  wrapper as a permissive mutation input and perform the wrong write.
  The proposed format needs an explicit protocol extension and a server-first
  rollout. A separate route is also viable. Keep ordinary v1 traffic unchanged.
- Choose the format **before** sending the write, using explicit deployment
  configuration or previously known capabilities. With no support or no
  candidates, use v1. A v1 endpoint rejects the new media type before
  dispatch. A generic 415 alone doesn't prove which layer answered, so
  don't automatically resubmit a write based on status alone.
  Keep query inputs out of URLs, custom headers and routine request logs.
  Avoid logging the composite body as the mutation's existing input preview.

## Implementation boundaries

### Rust and Axum

Keep the execution plan in the transport. Neither `Router` nor
[`Invalidator`](../rspc/src/invalidation.rs) needs to own an executor. The
endpoint already has the procedure registry. Opt in at the endpoint with a
query allowlist and explicit limits. For example, the following is a sketch
for the todo server's zero-argument context factory.

```rust
let app = Endpoint::new(procedures, move || todos.clone())
    .single_flight(SingleFlight::new()
        .allow(get.reference())
        .allow(list.reference())
        .max_queries(4))
    .mount("/rspc");
```

1. **Before execution**, validate the outer format, content type and body
   limit. Preserve the mutation's original input JSON for deserialization,
   including large numbers and custom deserializers. An invalid outer
   request fails before any write. Discard excess or unusable optional
   candidates without running application code.
2. **Finish the write.** [UnaryCollector](../crates/http/src/response.rs)
   currently drains hints and serializes the first item before checking
   for end-of-stream. Keep a bounded, valid base response and a structured
   copy or ownership of its hints until clean completion. Release the
   mutation stream and concurrency permit before optional reads. Preserve
   existing supervision of the write. Stop the mutation timer and end the
   supervised section before starting a separate refresh deadline. On
   disconnect or shutdown, abandon optional work. A base serialization
   failure remains an ordinary failure.
3. **Select candidates** by matching the full segmented path and JSON input
   against deduplicated hints. Resolve only permitted, registered queries
   from the same router. Never use a dot-joined string as proof that the
   segmented paths matched. A family hint accepts concrete requested inputs.
   It never asks the server to enumerate every possible input.
4. **Execute each query independently** through its own input, context,
   middleware, error, observation, timeout and output pipeline. Don't call
   the raw resolver directly. Restrict fan-out per write and across requests.
   A per-mutation cap alone cannot bound the aggregate number of reads.
5. **Return what fits.** Only append fully serialized, successful results.
   Reserve bytes for the mutation and all its hints first. Charge each
   read against its own limit and the whole response against LIM-02.
   A failed, denied, slow or oversized read leaves its hint intact.
   A late failure constructing the extended response can return the
   preserved base response. Do not retry the mutation.

For a prototype, start with four candidates, 8 KiB of extra request data,
two simultaneous reads and a shared 100 ms refresh deadline. Measure these
settings before choosing defaults. Count framing bytes, parsing work and
queued tasks. Run the disabled path without scanning the cache or allocating
refresh buffers.

### Context is the main constraint

[`TCtxFunc::exec`](../integrations/axum/src/extractors.rs) consumes request
parts. [Axum](../integrations/axum/src/endpoint.rs) parses declared headers
before building context, and extractors may consume extensions. Cloning
the mutation's final context could reuse a transaction, a path-specific
decision or privileges that the query never received. Even a fresh copy
of the original request parts still describes the mutation's method, URI
and route extensions.

Start with explicitly opted-in, request-independent context factories such
as the todo server's `move || todos.clone()`. Call the factory anew for each
query. Initially skip procedures relying on per-request credentials,
different headers, outer route-specific middleware or request extractors
that can't be reproduced. A zero-argument factory alone does not establish
that an outer HTTP layer is irrelevant. Applications must opt in only
where inner dispatch enforces the same read policy as a separate call.

For scoped reads later, require a fresh context builder for each target,
the target's header parsers and its own authorization middleware. Only use
credentials available on the original HTTP request. Never accept header
values in the JSON descriptor. A [client context ID](../packages/client/src/context.ts)
partitions a cache. It supplies no proof of access. Even matching IDs
cannot establish that different dynamic header providers are interchangeable.
If equivalence is uncertain, use the normal query with its own providers.
Return extended responses with `Cache-Control: private, no-store`.

### Cache application and ordering

Suppose A completes a todo and reads back `done: true`. Then B reopens it
and reads back `done: false`. B's response arrives first. Applying A's
delayed response would now mark the wrong value fresh, potentially forever.
Even picking the last *started* request can fail if the server commits
the writes in a different order.

[Next.js](https://nextjs.org/docs/app/guides/server-actions#sequential-dispatch-on-the-client)
queues actions per client. [React Router](https://reactrouter.com/explanation/race-conditions)
allows concurrent fetchers and discards stale revalidations. rspc should
preserve concurrent writes. A read embedded in a mutation has no separate
client-visible start time, so use ordinary invalidation when order is uncertain.

[The current adapter](../packages/tanstack-query/src/invalidation.ts)
cancels matching reads and invalidates their keys. Reuse its eligibility
rules and apply these additional checks for inline data.

- Snapshot only active, enabled, ordinary queries owned by this adapter,
  API and `QueryClient`. Preserve the original cache entry and exact input.
  Don't infer ownership from a key prefix alone. Keep credentials, callbacks,
  IDs and arbitrary cache metadata off the wire. Skip infinite queries,
  streams, disabled or static observers, custom request overrides and
  ambiguous cache identities. They keep their existing hint behavior.
- Before applying an item, match it back to the original request index,
  hint, cache instance, entry, context and input. Recheck after cancellation
  or any other await. Avoid recreating evicted entries. Store the raw query
  output so observer-specific projections still work.
- A pre-write fetch must never overwrite the new data. For an eligible,
  unchanged entry, cancel the older fetch before applying the refresh.
  Prefer falling back if the fetch or entry changed while the write ran.
  Apply accepted values together, then process hints for **all remaining
  matches**, including newly mounted queries. Finish before the normal
  mutation success callback, as the [existing adapter](../packages/tanstack-query/README.md#mutation-invalidation)
  does for invalidation.
- Start conservatively. Track an in-flight count and a write generation
  for each API and `QueryClient`, including ordinary adapter mutations.
  Skip inline data if another write was running at dispatch or started
  before application. This catches both sides of an overlap. Process the
  hints as usual, even if it costs an extra refetch. No callback waits
  for a queued mutation. Only narrow tracking to individual keys if
  measurements justify it.
- Also check an entry version captured at dispatch. A timestamp alone can
  miss same-tick updates. Never install inline data over a newer edit or
  after an account switch. An adapter cannot infer how to rebase arbitrary
  optimistic edits. Code that needs to keep those edits visible during
  refetch must manage them separately.
- A missing or malformed optional result, callback exception or failed
  refresh never rejects an already successful mutation. A lost or truncated
  HTTP response is different. The outcome may be unknown and replaying the
  write is unsafe. Record refresh outcomes separately from mutation errors.

## What to prove before shipping

Extend the existing todo test in a separate SFM example. Count both HTTP
calls and resolver executions after the initial cache fill. A correct final
cache alone could hide a second refetch.

| Scenario | Expected behavior |
| --- | --- |
| Only todo 1 is active | One POST, one detail read, zero list reads. Todo 2 stays fresh. Both lists go stale. |
| Todo 1 and the open list are active | One POST, two reads, no follow-up fetch. The completed list stays stale. |
| Both list filters are requested and one times out | Apply the successful filter, refetch only the missing active filter and preserve the write result. |
| An unrelated query or a mutation appears in the requests | Never execute it. A family hint covers only inputs of the named query. |
| A write fails or returns an invalid unary stream | No post-write reads and no cache updates. |
| Account changes, a query disappears or a newer optimistic edit lands | Never populate a different identity, revive an evicted entry or overwrite the edit. |
| Two writes overlap and finish in reverse order | Discard both inline results. Ordinary invalidation reconciles affected active entries. |
| Response budget runs out or shutdown begins during reads | Drop optional work. A valid mutation response still fits and its hints survive. |
| Either side lacks SFM support | Use ordinary v1 when capability is absent. Never replay a sent mutation automatically. |
| An SFM request reaches a v1 endpoint accepting arbitrary JSON input | Return 415 before invoking the mutation. |
| A read stalls while the mutation concurrency limit is one | A second write can acquire the released permit. The read has its own deadline. |
| A simulated replica trails the primary | Exclude the replica-backed query or route it to a consistent source. |

Include exact `null`, literal dots, input transforms, malformed indices,
duplicate keys, context mismatch, middleware denial, panics, old in-flight
fetches, newly mounted queries, disabled and infinite queries, disconnects
and per-request SSR isolation. Confirm the mutation result type and callback
contract remain unchanged.

Randomize write start, commit, read, delivery and cancellation order against
a model server with consistent reads and complete hints. After all successful
responses and refetches settle, every affected entry marked fresh must agree
with the model. Include ordinary mutations overlapping SFM and repeated
updates within one clock tick.

Compare the baseline and the opt-in path under low and high simulated
latency, varying the number and cost of active reads. Track p50 and p95
time to the write result and to fresh UI, request and response bytes,
resolver count, concurrent work and fallback frequency. A missed refresh
can cost the refresh deadline **plus** the normal round trip. Keep server
caching, optimistic updates, cross-client delivery and stream changes
independent of this experiment.
