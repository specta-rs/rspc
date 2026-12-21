# Single-flight mutation execution in rspc 0.5

A single-flight mutation (SFM) returns the write result and selected fresh
query data in one HTTP response. If three active queries would normally
refetch in parallel, returning all three with the write saves one network
round trip. Each query still runs once. Every hint survives, so the client
can refetch any missing results.

For setup and limits see the [TanStack guide](../packages/tanstack-query/README.md#single-flight-mutations).
The [HTTP profile](../PROTOCOL.md#single-flight-mutations) defines framing,
matching and failure behavior. Deploy the client and server together. Every
POST now wraps its input, even when SFM is off.

## Why the client offers inputs

Suppose a screen only shows the open list in the [todo example](../examples/invalidation).
Completing todo 1 invalidates both `get(1)` and the entire list family.
Following exact hints alone would fetch an unseen detail and miss the visible
filter. The client can offer `list(false)` and the server can refresh it once.
Inactive lists and details still become stale.

- Rust resolves `.single_flight(true)` through router nesting and merging.
  A procedure can override the inherited setting. The generated
  [metadata](../rspc/src/languages/typescript.rs) describes eligible paths.
  The mutation's hints remain the only declaration of what changed.
- TanStack separately opts in. The adapter sends recent active inputs first,
  breaking ties by query hash. Some inputs may reach an unrelated mutation's
  request logs. Set `singleFlight: false` on sensitive queries or writes.
- The [plain client](../README.md) opts in per call with `.execute()` and
  `.at()`. Each descriptor belongs to its issuing client. The mutation
  supplies context once. Typed result slots preserve the caller's order
  through filtering and deduplication. Missing slots are `undefined` and
  JSON `null` is a successful value. Ordinary `.mutate()` returns just data.

The client controls how many candidates it offers. The server applies the
smaller read limit after matching, checking eligibility and removing duplicates.
This lets a relevant input near the end of the list qualify even with a
one-read budget. The [research note](single-flight-mutations.md) compares
this approach with other frameworks and direct cache updates.

## One request, several calls

The [Axum driver](../integrations/axum/src/endpoint.rs) owns scheduling.
Its private `run_call` runs each target through the existing procedure
pipeline. The [HTTP crate](../crates/http/src/lib.rs) handles bytes and
matching without a runtime dependency. The procedure core needs no nested
executor or blanket `TCtx: Clone` bound.

1. Validate routing, framing and size before application code. Keep the
   original JSON for deserialization. A parsed value can collapse duplicate
   members or round numbers, so skip ambiguous offers.
2. Run the mutation with normal admission, supervision and middleware.
   The [shared encoder](../crates/protocol/src/lib.rs) drains hints when
   serializing its first success. Require a clean end of stream and a valid
   base response before using that snapshot.
3. Release the stream, mutation permit and shutdown guard. Match the offered
   segmented paths and inputs to hints, then check server policy and context.
   Reads run in the request task so disconnect or shutdown cancels optional work.
4. Each query has its own limits and observer event linked to the write by
   parent trace ID. Use the actual target key and input for its preview.
   Append only complete successes that fit both the remaining mutation
   response space and the separate optional output budget.

When the parent budget cuts a read short during encoding or at the deadline,
Axum records `CallOutcome::RefreshSkipped` with no HTTP status. Devtools keeps
the trace and excludes it from procedure statistics and error filters. A
query that hits its own timeout or response limit still records a failure.

A database commit is an **application contract**. rspc can observe the end
of the procedure stream. A transaction committed by an outer HTTP layer
after the response would still be open. Commit inside the procedure or its
middleware before reporting success, or leave SFM disabled. Compare
[Django's commit callbacks](https://docs.djangoproject.com/en/5.2/topics/db/transactions/#performing-actions-after-commit)
and [Spring's transaction-bound events](https://docs.spring.io/spring-framework/reference/data-access/transaction/event.html).
A later read can see another writer's commit. There is no shared snapshot.

## Authentication

Axum extracts a cloneable root once per admitted request. Pass a factory
such as `|parts: axum::http::request::Parts| AppContext::from_request(parts)`
or `|()| ctx.clone()` when no request data is needed.

When both sides opt in, each matched read clones the root captured before
mutation middleware and runs its own middleware. Clones can share state.
Keep transactions, writable cookie jars and mutable permissions out of the
snapshot. Recheck permissions in each query, disable inline reads on session
changes and partition browser caches by session for ambient credentials.

For unary HTTP replies, initialize a context field with
`rspc_axum::ResponseMeta::default()` and install the primary handle with
`Endpoint::new(procedures, make_context).response_meta(|ctx, reply| ctx.reply = reply)`.
Axum takes the snapshot first. Use `ctx.reply.set("x-request-id", id)?`,
`append` for repeated values and `append_cookie` for each serialized cookie.
These writes apply only on success. To clear a revoked session specifically
on a middleware 401, use
`ctx.reply.on_middleware_error(401).append_cookie("sid=; Max-Age=0; Path=/")?`.
Writes through inactive or sealed handles return `ResponseMetaError::Closed`.
Axum skips inline reads for every committed cookie, including renewals.
Disable single-flight on other identity-changing writes yourself.

The [Clerk example](../examples/auth-clerk/web/src/e2e.test.ts) resolves
Alice's provider once for the POST. Each procedure parses its own declared
headers and runs its own middleware. A denied profile read leaves the write
successful. Bob's cache stays untouched. Even optional query header keys
must be declared on the mutation. Disable SFM for writes that change
credential-derived state, including roles embedded in a token.

The adapter matches single-flight eligibility by canonical public context ID
(and explicit `null` vs absent) on the same client root and `baseKey`, following
the exact same contract as TanStack Query cache keys. Recreating
`contextHeader(...)` closures across React renders keeps single-flight intact;
distinct permission scopes must use distinct public IDs. Keep server renders
isolated. A normal refetch resolves the query's own providers again.

## Two cases where fallback alone is insufficient

**A valid write near the body limit.** Adding a descriptor to a 2 MiB
request can turn a valid write into a 413 before the server sees the input.
Give the base envelope and optional field separate byte budgets. The HTTP
reader still needs a hard total bound before parsing. For every mutation, even
when SFM is disabled, allow the base limit plus the fixed refresh allowance,
then verify the base envelope independently so ordinary input cannot borrow
the allowance. Count UTF-8 bytes including separators. With an explicit
lower transport or proxy limit, trim or omit offers before dispatch.
An unknown lower intermediary limit can still reject the request. Never
retry a write to discover the limit.

**An absent field versus an explicit null.** The TypeScript generator
[describes deserialization inputs](../rspc/src/languages/typescript.rs)
while [exact hints serialize Rust values](../rspc/src/invalidation.rs).
A query for `{ "done": false }` can deserialize to the same Rust value as
`{ "done": false, "limit": null }`. Those remain different cache keys.
The exact hint can miss both the optional refresh and ordinary invalidation.
Use a consistent wire shape or invalidate the family when aliases are possible.
Do not silently erase nulls or fill defaults in a generic JSON matcher.

## Applying results

[The adapter](../packages/tanstack-query/src/invalidation.ts) snapshots
active, successful, idle queries owned by this client and cache. It checks
the query function and every observer. Streams, infinite queries, custom
request overrides and static or invalidated entries use normal invalidation.

A completes a todo and reads back `true`. B reopens it and reads back
`false`. B's reply arrives first. Applying A's delayed result would leave
the wrong value marked fresh. Request start order also cannot prove
commit order.

- Track a monotonically increasing write generation and active count scoped
  to the API client and cache. Skip only writes explicitly classified as
  non-invalidating. If stale bindings misclassify a write and hints arrive,
  advance the generation and reconcile those hints. A tracked write
  that began during another tracked write or saw one start before application
  discards its inline results. Use the normal hint path. No global mutable
  state, mutation queue or time-based ordering. This covers participating
  writes only. Other clients still need their own invalidation mechanism.
- Apply only to the same live, idle, unchanged entry, with the same input,
  provider handles and identity. Check the entry's version and invalidation
  state, including edits and fetches since dispatch. Skip entries already
  invalidated or fetching at dispatch. Recheck after any await. Never
  recreate an evicted entry or overwrite an intervening optimistic edit.
- Reject duplicate, out-of-range, malformed and unhinted results. Reuse
  the [existing exact and family predicate](../packages/tanstack-query/src/invalidation.ts).
  Store raw successful outputs before observer projections. Exclude only
  those specific entries from ordinary cancellation and invalidation.
  A stale sibling filter, a newly mounted query and a failed refresh
  still receive their hints. Await active fallback refetches before the
  normal mutation success callback. Replace in-flight loads immediately so
  an awaiting `fetchQuery` follows the new request even without an observer.
  Idle inactive entries can stay stale.
- A cache failure after partial application should attempt ordinary
  invalidation for any matches still outstanding. Report it separately.
  The mutation stays successful even if that repair also fails.

**Why keep the broad counter?** An unrelated autosave can cause an extra
refetch. Tracking a revision on each matching cache entry avoids that, but
every adapter must then record every affected entry before awaiting
cancellation. Keep this option for workloads where unrelated writes often
overlap.

A small design model enumerated the 34,650 orderings of three writes, each
with dispatch, commit, read and delivery in that order. All writes targeted
one key. Reads were consistent and fallback refetches instantaneous. With
complete hints, unconditional application ended stale in 6,360 orderings.
Both counter strategies ended fresh in all of them. When one write omitted
its hint, **both could end stale**. The model omits real network and cache
behavior. The [adapter tests](../packages/tanstack-query/src/index.test.ts) also
exercise delayed refetches, shuffled replies and cache edits.

## Delivery alternatives

A buffered result gives the mutation one completion point. TanStack already
awaits active refetches before success, so the first byte can arrive later
while the UI settles earlier. [Incremental delivery](https://www.apollographql.com/docs/react/data/defer)
would need separate write and reconciliation signals, a terminal frame
and rules for missing frames. Revisit it if waiting for slow reads proves
costly. A timed-out read can cost the full deadline plus a normal refetch.

Connection reuse is independent of this decision.
[HTTP/2](https://www.rfc-editor.org/rfc/rfc9113.html#section-6.4) already
allows independent cancellation. A socket would still need per-call
credentials and correlation. A live session would also need observer
registration, ordering and resynchronization. Only the cache knows when
a prefetched query becomes visible without a fetch. HTTP SFM keeps results
local to the original reply. Losing that reply leaves the write outcome
unknown. Never replay a write or deliver its reads to a new session.

The [transport result](../packages/client/src/types.ts) carries data, hints
and indexed successes. The Tauri plugin includes hints with the confirmed
write. It returns no inline query results, so TanStack Query follows its
ordinary invalidation and refetch path.

## Local HTTP measurement

One run used the debug todo server on loopback, Node 24, a single active
`get(1)` observer with infinite stale time, and the same `complete(1)`
mutation in both modes. Before each call the cache was reset to an open
todo. The server accepted repeated completion. The fetch wrapper added the
listed delay once per HTTP request. Each row covers 20 iterations after
four warmups. Times are milliseconds, measured from mutation dispatch.

| Added delay | Mode    | POST headers p50 / p95 | Observer fresh p50 / p95 | Mutation settled p50 / p95 | Requests | Body bytes |
| ----------- | ------- | ---------------------- | ------------------------ | -------------------------- | -------- | ---------- |
| 0 ms        | Refetch | 0.46 / 0.59            | 1.02 / 1.33              | 1.05 / 1.37                | 2        | 156        |
| 0 ms        | Inline  | 0.57 / 0.67            | 0.67 / 0.79              | 0.69 / 0.82                | 1        | 216        |
| 25 ms       | Refetch | 26.88 / 27.04          | 53.58 / 54.44            | 53.63 / 54.53              | 2        | 156        |
| 25 ms       | Inline  | 27.15 / 27.36          | 27.41 / 27.60            | 27.46 / 27.65              | 1        | 216        |

Body sizes include the POST request and all JSON response bodies. They
exclude URLs, headers and network framing. Fetch resolving is a proxy for
first byte. The inline runs had no fallback requests. This small experiment
covers one inexpensive read. It does not estimate tail latency under load
or the cost of verification against a remote identity service.
