# RFC — Executing procedures in rspc 0.5

**HTTP implementation.** [Protocol v2](../PROTOCOL.md) specifies the wire
format. This note records the design decisions and alternatives. Tauri
hint delivery remains separate. By default the Axum endpoint shares 64 optional
read slots across requests. These initial limits still need production measurements.

**One HTTP request can run several procedures. Each procedure gets its own
context and middleware.** Keep the existing procedure runtime. Extract the
code that runs one call in Axum and use it for the original mutation and
each requested query. Keep the decision to run another call outside the
resolver.

The first use is an authenticated single-flight mutation (SFM). Alice saves
her bio. The response includes the write result and her refreshed profile.
Bob's open profile stays untouched. If Alice can still write but loses
permission to read her profile, the write succeeds and the ordinary query
path handles the denial.

[Developer experience](#developer-experience) · [Alternatives](#three-designs)
· [Execution](#one-request-several-calls) · [Protocol](#http-contract)
· [Cache behavior](#applying-results) · [Implementation](#implementation-order)

## Developer experience

Enable the optimization on a group of procedures in Rust. Keep declaring
changes exactly once in the mutation with `changes.invalidate(profile.at(()))`
or `changes.invalidate_all(list.reference())`. No handler calls another handler.

```rust
let me = Router::new()
    .single_flight(true)
    .register("profile", profile)
    .register("updateBio", update_bio);

let (procedures, types) = Router::new().nest("me", me).build()?;
let app = Endpoint::new(procedures, move || ctx.clone())
    .single_flight(rspc_axum::SingleFlight::new().max_reads(12))
    .mount("/rspc");
```

The proposed policy inherits through nesting and merging. A procedure can
override it with `.single_flight(false)`. On a mutation it allows requesting
reads. On a query it allows serving that read in another response. The
default is off. An enabled namespace is a convenient way to opt in both.
An opt-in asserts that the query can see committed writes and that all
required read checks run during procedure dispatch. Exclude session changes,
operations committed outside rspc, and reads served from lagging replicas.

Use generated runtime metadata alongside the procedure types. For illustration,
`rpc` contains the existing context header map plus the eligible paths.
The adapter can discover candidates without a second list of dependencies.
The client must separately enable automatic offers. Set `singleFlight: true`
to accept the server ceiling or choose a smaller budget as below.

```ts
import { rpc, type Procedures } from "./bindings";

const client = createClient<Procedures>({ transport: httpTransport({ url }), ...rpc });
const api = createTanstackQueryUtils(client, { singleFlight: { maxReads: 6 } });

const context = { clerkAuth };
const profile = useQuery(api.me.profile.queryOptions({ context }));
const save = useMutation(api.me.updateBio.mutationOptions());
save.mutate({ input: "Writing with rspc", context });
```

A plain client can ask for a typed result without a cache, a subscription,
or React. Keep the common `.mutate()` call returning just the mutation's
declared output. Expose one lower-level operation for callers and adapters
that need the whole result.

```ts
const result = await client.me.updateBio.execute("Writing with rspc", {
  context,
  refresh: [client.me.profile.at(null)] as const,
});

const updated = result.data;          // Profile
const fresh = result.refreshed[0];    // Profile | undefined
const hints = result.invalidations;   // readonly Invalidation[]
```

`.at()` is a local descriptor. Only queries have it. It checks the external
input, captures the originating client and performs no I/O. A plain caller
supplies context once, on the mutation. Check that the selected queries
can use that context when composing `.execute()`. A query that needs another
identity belongs in a separate call. The client preserves tuple positions
even when it omits candidates.
A missing slot is `undefined`. A successful JSON `null` is data. Reject wrong
input, missing required context and mutation descriptors at compile time.
Check client ownership at runtime, even for structurally identical APIs.

## Three designs

| Question | Server follows exact hints | Client offers active reads | Recommended combination |
| --- | --- | --- | --- |
| Who selects the read? | The server uses the input in the hint after a client opts in. | The client sends active inputs. The server intersects them with hints. | The adapter offers eligible reads automatically. Plain callers choose explicitly. |
| Context | Build each call from a borrowed request scope. | Clone a request context and apply each target's layers. | Rebuild the root context from reusable inputs. Keep owned, non-cloneable contexts valid. |
| Response | JSON Lines with a write result, keyed query frames and a terminal frame. | One JSON document with keyed read results. | One bounded document with successful indexed results and all hints. |
| Main benefit | Small request and early write acknowledgement. | Handles arbitrary active filters while skipping unused reads. | Keeps the current cache completion semantics and requires no new scheduler in core. |
| Main cost | Can refresh unseen details. Whole-family hints cannot identify visible filters. | Sends some inputs that the write never touches. | Adds generated runtime data and can delay the first response byte. |

The decisive case is the [todo example](../examples/invalidation/src/main.rs).
A screen showing only the open list needs `list(false)` when todo 1 moves
to the completed list. Following the exact hint alone runs `get(1)`, which
the screen doesn't need, and still requires another round trip for the list.
With candidates, the client offers only `list(false)`. The server runs it
once. The cached completed list and detail still become stale.

The separation follows [Solid 2.0's transport hooks](https://docs.solidjs.com/reference/solid-web/server-functions/single-flight/)
and [SvelteKit's client-requested instances](https://svelte.dev/docs/kit/remote-functions#Single-flight-mutations).
A general registry can wait until two independent payload kinds need it.
[React Router's documented fetcher flow](https://reactrouter.com/explanation/race-conditions)
starts revalidation after the action response. It offers a useful comparison
for handling races between concurrent requests. The
[research note](single-flight-mutations.md) covers more precedents.

## One request, several calls

### What already exists

| Owner | Existing responsibility | Proposed change |
| --- | --- | --- |
| [Router](../rspc/src/router.rs) | Resolves nested paths, rejects flattened key collisions, applies policy and builds type information. | Resolve eligibility once and expose it to procedures and binding generation. |
| [Procedure](../crates/procedure/src/procedure.rs) | Parses declared headers and executes a typed middleware chain through an erased handler. | Keep this call boundary. No new public executor, runtime dependency or blanket `TCtx: Clone` bound. |
| [HTTP](../crates/http/src/lib.rs) | Validates bytes and frames output without doing I/O. | Decode the envelope, match candidates and assemble a bounded response. Keep scheduling outside this crate. |
| [Axum](../integrations/axum/src/endpoint.rs) | Constructs context, runs calls, supervises writes and records outcomes. | Extract a private single-call path and a separate post-write loop. |
| [TypeScript client](../packages/client/src/index.ts) | Maps typed calls to transports. | Preserve path segments until the HTTP boundary and expose the complete result through `.execute()`. |
| [Cache adapter](../packages/tanstack-query/src/invalidation.ts) | Matches hints, cancels and refetches stale queries. | Offer concrete inputs and exclude only successfully reconciled entries from the existing invalidation path. |

[Testing](../rspc/src/testing.rs) already runs procedures without HTTP.
[Tauri](../integrations/tauri/src/lib.rs) has its own lifecycle and currently
rejects procedures requiring context headers. Neither should inherit Axum's
network or scheduling policy. A second runtime that needs the same scheduling
would be evidence for extracting more. For now, keep sharing procedure
execution and the pure protocol code.

### What a persistent connection changes

Keep the HTTP contract below independent of socket support. Reusing a
connection, delivering reads with a write, and tracking what a client
observes are three separate decisions.

| Mechanism | What the server needs to remember |
| --- | --- |
| Connection reuse | How to deliver and cancel outstanding calls. [HTTP/2](https://www.rfc-editor.org/rfc/rfc9113.html#section-6.4) already allows one stream to be cancelled independently. |
| Single-flight mutation | The candidate list for this call until its reply is complete. A result index has meaning only within that list. |
| Live query session | Which inputs are active, under which identity, and how to resume or replace that state after a disconnect. |

For example, prefetching `list(false)` and displaying a cached
`list(false)` can produce **one fetch and two changes in visibility**.
The [adapter's query function](../packages/tanstack-query/src/index.ts)
sees the fetch. Only the cache knows when the first observer mounts and
the last one leaves. Switching that function to a socket cannot communicate
either event. Conversely, [GraphQL over SSE](https://github.com/enisdenjo/graphql-sse/blob/master/PROTOCOL.md#single-connection-mode)
shows how ordinary HTTP requests can control a shared event stream.

The shared contract ends at a logical call. Preserve segmented paths, input,
call-local context, cancellation and the mutation result. Each transport
owns encoding, correlation and credential delivery. Keep SFM results in
the originating mutation's terminal reply. If it is lost, the write outcome
is unknown. Never replay the write or apply a buffered result to a new
session. A later live query feature would need separate observer lifecycle,
resynchronization and ordering rules. It adds no session ID, reconnect
handshake or cancellation frame to HTTP SFM.

### Request scope and authentication

Start with the existing [zero-argument factory](../integrations/axum/src/extractors.rs).
This supports authenticated calls today. Both the [Clerk](../examples/auth-clerk/src/main.rs)
and [WorkOS](../examples/auth-workos/src/main.rs) applications build their
root state this way. In Clerk, [the auth layer](../examples/auth-clerk/src/auth.rs)
verifies the session and a separate layer can require organization membership.

- **Once per request**, retain the incoming headers needed for selected
  calls, shared application resources, cancellation and trace information.
  Keep credentials in HTTP headers. Never include them in descriptors,
  cache metadata, traces or generated bindings.
- **Once per procedure**, parse its declared headers, build a fresh root
  context, deserialize its public input and run its middleware. Different
  middleware may produce unrelated inner context types. Never pass the
  mutation's transformed context, permissions or transaction into a query.
- **When the factory consumes Axum request parts**, keep normal calls working.
  Skip follow-ups unless the application supplies a repeatable factory.
  This includes session authentication through a cookie extractor.
  Cloning the request can replay the wrong URI and method or share a
  transaction held in an extension. A later borrowed factory could take
  immutable request facts and a target path and kind.
- **When the write changes anything derived from credentials**, disable
  follow-ups on that write. Changing a role can leave stale claims even
  if the user and workspace IDs stay the same. Cache eviction on sign-out
  remains an application concern.

The first refactor passes a lazy context factory into the private call
driver. The ordinary call can still consume the original request parts.
For SFM, add an optional constructor to the existing factory trait, for
example `const REBUILD: Option<fn(&Self) -> TCtx> = None`. Only the
zero-argument implementation supplies it initially. Check availability
before scheduling work and invoke it inside the same panic boundary as
an ordinary context. No dummy HTTP request or blanket clone bound is needed.

For the first implementation, require every declared query header key to
be declared by the mutation, including optional keys. A required header must
actually be present and pass the query's parser. A cache adapter has to
compare the query's independently configured context with the mutation's.
Accept the same provider object or the same explicit absence. A stable ID
can outlive a permission change. Two independent providers can also use
the same account ID but have different scopes. An authorized result under
one provider need not belong in the other's cache.

Creating a provider in each component will miss this optimization even
when the IDs agree. Share one provider per signed-in scope, for example
through a React provider. Never share it between server renders. If the
adapter cannot prove equivalence, use ordinary invalidation. The plain
client's explicit request has no second provider to compare.

The [context provider](../packages/client/src/context.ts) resolves once for
the outgoing HTTP request. Recheck authorization for every call against
those received headers. A fallback fetch resolves its own providers again.
Clarify this distinction in CTX-06. Header values and verified identities
are different things. Do not memoize authorization decisions across a write.
The [gRPC interceptor model](https://grpc.io/docs/guides/interceptors/)
is a useful precedent for keeping cross-cutting behavior per call.

### Call order

The following pseudocode shows where optional work starts. A call has a
resolved target, raw input, header lookup and a way to build context.
Only the outer driver can dispatch another call.

```text
write = await run_primary_call(request)
if write.failed or write.hints.empty or request.candidates.empty:
    return write.response

matches = select_queries(request.candidates, write.hints, router)
for each completed read in run_bounded(matches, request.scope):
    if read.succeeded and write.response.can_fit(read):
        write.response.include(read.index, read.data)
return write.response
```

1. Validate routing, method, media type, byte limit and the outer JSON
   envelope before application code. Preserve the existing order of errors.
2. Run the write through the ordinary call path, including header parsing,
   permit acquisition, context construction and middleware. Collect hints
   locally. A hint may be recorded while the handler still holds a lock.
3. Require one successful output, clean end of stream and a valid serialized
   base response including all hints. Retain the structured hints alongside
   those bytes in the [unary collector](../crates/http/src/response.rs).
   Freeze the queue at the first successful item, as today. Ignore hints
   added after that point. Discard the snapshot on a failed end check.
   Release the stream, mutation permit and supervision guard before reads.
4. Match accepted candidates against hints and server policy. Dispatch only
   registered unary queries. Each read reuses the ordinary path from header
   parsing through output validation and gets its own timeout, size limit
   and observer event. It cannot schedule more work.
5. Append only complete results that fit. Stop when the refresh budget runs
   out, shutdown starts or the caller disconnects. Preserve supervision of
   the original write independently. Return the base response if assembly
   of optional data fails.

A database commit is an **application contract**. rspc can observe the end
of the procedure stream. A transaction committed by an outer HTTP layer
after the response would still be open. Commit inside the procedure or its
middleware before reporting success, or leave SFM disabled. Compare
[Django's commit callbacks](https://docs.djangoproject.com/en/5.2/topics/db/transactions/#performing-actions-after-commit)
and [Spring's transaction-bound events](https://docs.spring.io/spring-framework/reference/data-access/transaction/event.html).
A later read can see another writer's commit. There is no shared snapshot.

Keep one trace with distinct call IDs and links from reads to the write.
Use the target's key for each record, since the incoming URL names the
mutation. Record skipped and failed reads separately. Do not log the
combined body as a mutation input preview. Keep request-level timing
separate from mutation execution time.

## HTTP contract

Use one breaking change to the POST format. Every POST carries an
`application/json` object with a required `input`, including `null` for unit.
Only mutations can include `refresh` and optional `maxReads` and `timeoutMs` fields.
GET input encoding and subscription SSE
framing stay unchanged. Update clients, server and fixtures together.
There is no protocol negotiation, wrapper detection or automatic write retry.

Here the open list and first detail are active. Array position is the
request-local identifier. Keep the original indices through filtering,
deduplication and concurrent execution.

```http
POST /rspc/todos.complete
Content-Type: application/json

{
  "input": 1,
  "maxReads": 6,
  "refresh": [
    { "path": ["todos", "get"], "input": 1 },
    { "path": ["todos", "list"], "input": false }
  ]
}
```

```json
{
  "type": "ok",
  "data": null,
  "invalidations": [
    { "path": ["todos", "get"], "input": 1 },
    { "path": ["todos", "list"] }
  ],
  "refreshed": [
    { "index": 1, "data": [{ "id": 2, "done": false }] },
    { "index": 0, "data": { "id": 1, "done": true } }
  ]
}
```

- **Parsing.** Reject an oversized body, malformed JSON, missing or duplicate
  required fields and invalid outer framing before dispatch. Preserve raw
  input slices, for example with borrowed `serde_json::value::RawValue`.
  Enable the feature explicitly in the HTTP crate. Avoid converting mutation
  inputs through a JSON value tree. Skip individual unusable candidates
  without changing the write. Count their original positions.
- **Matching.** Require a nonempty segmented path and explicit input in every
  candidate. Compare the complete path with an emitted hint before using
  the router's unique flattened key for lookup. A hint without input covers
  all concrete inputs of that family. Otherwise require exact matching JSON
  values, independent of object field order. Skip ambiguous representations
  such as duplicate object keys or numbers that cannot round-trip. Deserialize
  the requested input through the query's normal input type.
- **Eligibility.** Check actual server policy, kind, declared context and
  budgets regardless of client metadata. Execute at most once per identical
  path and input. Use the first index for a duplicate and let the client
  map that slot back to all identical descriptors it coalesced before sending.
  Always retain all hints. Omit empty optional arrays and send
  `Cache-Control: private, no-store` on responses carrying refreshed data.
- **Failure.** A write error yields no follow-ups. A query denial, panic,
  domain error, timeout, malformed output or oversize result leaves a gap.
  A valid base response always survives a failed refresh. An incomplete
  HTTP response leaves the write outcome unknown. Never replay it.
- **Budgets.** Inspect at most 32 descriptors within 8 KiB of extra request
  data including optional `maxReads` and `timeoutMs` fields. Clients can
  lower the offer count locally with `maxCandidates`. Apply the smaller
  read count **after** matching and use the shorter post-write deadline.
  Zero on either side disables inline reads. Axum defaults to two concurrent
  reads per mutation and 100 ms total. Bound aggregate work with a shared
  nonblocking permit pool. Skip reads under load. Never extend a procedure's
  own limit. Include framing and reserve all base bytes first. Cap optional
  output independently (default 256 KiB), even for an unlimited mutation.
  The tighter of that cap and the remaining response space wins.

### Two cases where fallback alone is insufficient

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

No extra headers or vendor media type are needed with a coordinated protocol
change. The body keeps variable-sized inputs under the HTTP body budget.
An adapter should only offer inputs suitable for inclusion in another
procedure's request. Some offered inputs will be unrelated to the write.
Where that is unacceptable, disable automatic offers for that query or
use the explicit client.

### Buffered versus incremental delivery

Start buffered. The [current HTTP client](../packages/client/src/http.ts)
already awaits invalidation and the adapter awaits active refetches before
success. A later first byte and an earlier settled UI are both possible.
One document gives callers one completion point.

The strongest alternative is a stream of JSON lines. The first would carry
the confirmed write, hints and promised indices. Each result would carry
an index, followed by a terminal frame. Missing frames after a confirmed
write would trigger ordinary invalidation. Before the first frame, a lost
response would still mean an unknown outcome. This would require distinct
write and reconciliation completion signals, cancellation rules after the
first frame and incremental parsing. [Apollo's incremental delivery handlers](https://www.apollographql.com/docs/react/data/defer)
illustrate the extra client contract.

Revisit streaming if measurements show a material cost to waiting for the
slowest eligible read or if early acknowledgement is a product requirement.
SSE subscriptions continue independently. A later batch can reuse the single
call path and indexed results, but needs explicit ordering and per-item
failure rules. Bundling calls would not imply a transaction like
[Elixir's Ecto.Multi](https://ecto.hexdocs.pm/Ecto.Multi.html).

## Applying results

### One transport result

Return one result from the transport to the client. Normalize missing arrays
to empty collections. Map indices to each caller's original descriptor list
after validation. A cache adapter consumes this result through the same
execution path as the plain client. No independent callbacks for hints and
refreshes are needed.

```ts
type MutationResult<T> = {
  data: T;
  invalidations: readonly Invalidation[];
  refreshed: readonly { index: number; data: unknown }[];
};
```

The public `.execute()` maps the sparse wire list to typed slots.
`.mutate()` unwraps `data`. Replace the existing `onInvalidate` hook at
the same time as updating its consumers. A transport without SFM support
can supply hints and no refreshed values. A cache error after success
must never reject the mutation or invite a retry.

Use Tauri as a separate test of this contract. The [IPC plugin](../integrations/tauri/src/lib.rs)
currently sends output without draining invalidation hints and the
[client](../packages/tauri/src/index.ts) resolves on the first value.
Deliver hints with the confirmed mutation result, since a later message
would be missed. Verify that a mutation can invalidate the right cache
entries with `refreshed: []`. This needs no inline execution or HTTP framing
in Tauri and can ship independently of HTTP SFM.

### Automatic selection

1. Emit eligible query paths and eligible invalidating mutation paths
   from the router's resolved policy. List mutations built without an
   invalidator separately under `nonInvalidatingMutations`. Use the same segmented paths on both
   sides. Extend the [runtime export](../rspc/src/languages/typescript.rs)
   that already emits context header names. The manifest contains no user
   data and carries no authority. Missing metadata means no automatic offers.
   It does not declare which query each write changes. Emit no SFM fields
   for routers that never opt in. If the deployed endpoint cannot repeat
   its context factory, it simply returns the full hints.
2. On eligible mutations, snapshot active, enabled, ordinary queries
   belonging to this client and `QueryClient`. Record ownership and the
   provider handles on the adapter's query function, outside serializable
   cache keys. A shared `baseKey` alone cannot establish ownership.
   Skip streams, infinite queries, static or disabled observers, custom
   request overrides and uncertain or inconsistent identities. Keep normal
   hint semantics for them.
3. Prioritize eligible inputs deterministically, using most recent successful
   data update first and stable cache key order for ties. This is a simple
   heuristic. Exclude oversized or unserializable offers individually.
   Normalize unit input to `null`. Snapshot the serialized input and original
   entry. If nothing qualifies, send just the input. No cache scan is
   needed for a disabled or non-invalidating mutation.
4. Require adapter opt-in with `singleFlight: true` or `singleFlight: { maxReads }`.
   Allow per-mutation or per-query `singleFlight: false` for privacy or cost.
   An opt-out changes only the optimization. Hints still reach the cache.

### Ordering and partial success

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
  normal mutation success callback. An inactive entry can stay stale.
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
behavior. The implementation tests must include
asynchronous cancellation, delayed refetches and cache edits.

## Implementation order

**First, extract one call in Axum.** In [the endpoint](../integrations/axum/src/endpoint.rs),
`handle_request` owns routing, body handling, target header parsing and HTTP
response headers. The private `run_call` checks the parsed headers, handles
admission and supervision, polls the context and runs the target. It returns
unary bytes or a subscription response. Follow-ups belong in the outer
driver after the supervised write returns. This extraction keeps v1 behavior.

**Then ship authenticated SFM end to end.** Land resolved policy and generated
metadata, the breaking protocol, Axum execution, the typed client, cache
integration, examples and tests together. Update [the protocol](../PROTOCOL.md)
and all POST fixtures, including POST queries and subscriptions. Check
custom transports and document the unsupported [legacy Rust client](../crates/client/src/lib.rs).
No dual parser or silent write retries. Direct cache writes, server caching,
resource dependencies, batching and cross-client delivery remain independent.

### Acceptance criteria

| Case | Observable result |
| --- | --- |
| [Clerk](../examples/auth-clerk/web/src/e2e.test.ts) with Alice and Bob active | One POST. Alice's provider resolves once. The write and profile read each run auth. Alice updates and Bob stays untouched. Count the profile resolver because the write itself also returns a profile. |
| Query has stricter middleware | A denied read supplies no data. The write succeeds. A normal refetch can surface its own error. |
| Same ID, different providers, missing tenant, changed account or consumed extractor | No unsafe inline application. Ordinary identity and refetch rules remain in force. |
| [Todos](../examples/invalidation) with only the open list active | One POST, one list read and no detail read. Other matching cache entries go stale. |
| Four irrelevant candidates precede one valid match | The read budget still admits the fifth candidate. |
| Server limit two, client asks for one or eight | One or two matched reads respectively, all hints retained. |
| Generated metadata without adapter opt-in | No automatic offers. Ordinary invalidation still runs. |
| A write alone fills its byte budget | Adding offers within the separate allowance still fits. Excess base input fails before dispatch. |
| A filter omits a nullable field that Rust serializes as null | Exact keys stay distinct. A family hint covers both. |
| Mutation fails, produces two items or cannot serialize its base response | No follow-up work. |
| One read fails, times out or cannot fit | Other successful data is retained. The base response and every hint survive. |
| A read stalls while a second write starts | Mutation permits are free. Shutdown and disconnect cancel optional work. |
| Malformed indices, explicit null, literal dots or transformed input | No wrong entry is populated. Unusable results fall back individually. |
| Overlap, eviction, account switch or optimistic write | No superseded inline value wins. Test randomized interleavings against a consistent model server with complete hints. |
| Disabled policy or missing metadata | No candidate scan, extra context creation or optional read buffers. |
| Generated clients | Type tests cover tuple output, invalid descriptors, context requirements and unchanged ordinary mutation output. Verify every supported export layout. |

Compare ordinary invalidation and SFM with the same resolver work under
low and high simulated latency. Measure time to first byte, mutation promise
resolution and visible fresh data separately. Record p50 and p95, transferred
bytes, middleware and resolver counts, rejected candidates and fallback rate.
Include a slow outlier and an overloaded server. A failed refresh can cost
the full refresh deadline plus a normal refetch. Keep budgets provisional
until measured.

### Local HTTP measurement

One run used the debug todo server on loopback, Node 24, a single active
`get(1)` observer with infinite stale time, and the same `complete(1)`
mutation in both modes. Before each call the cache was reset to an open
todo. The server accepted repeated completion. The fetch wrapper added the
listed delay once per HTTP request. Each row covers 20 iterations after
four warmups. Times are milliseconds, measured from mutation dispatch.

| Added delay | Mode | POST headers p50 / p95 | Observer fresh p50 / p95 | Mutation settled p50 / p95 | Requests | Body bytes |
| --- | --- | --- | --- | --- | --- | --- |
| 0 ms | Refetch | 0.46 / 0.59 | 1.02 / 1.33 | 1.05 / 1.37 | 2 | 156 |
| 0 ms | Inline | 0.57 / 0.67 | 0.67 / 0.79 | 0.69 / 0.82 | 1 | 216 |
| 25 ms | Refetch | 26.88 / 27.04 | 53.58 / 54.44 | 53.63 / 54.53 | 2 | 156 |
| 25 ms | Inline | 27.15 / 27.36 | 27.41 / 27.60 | 27.46 / 27.65 | 1 | 216 |

Body sizes include the POST request and all JSON response bodies. They
exclude URLs, headers and network framing. Fetch resolving is a proxy for
first byte. The inline runs had no fallback requests. This small experiment
covers one inexpensive read. It does not estimate tail latency under load
or the cost of verification against a remote identity service.
