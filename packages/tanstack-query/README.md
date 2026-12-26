# @rspc/tanstack-query

Framework-agnostic [TanStack Query](https://tanstack.com/query) v5 utilities for
[rspc](https://rspc.dev). It builds query keys, query/mutation options, and
subscription helpers on top of an `@rspc/client` client and works with
`@tanstack/react-query`, `@tanstack/solid-query`, `@tanstack/vue-query`,
`@tanstack/svelte-query`, and a standalone `QueryClient`.

## Install

Install `@tanstack/query-core` explicitly next to your framework adapter:

```sh
pnpm add @rspc/tanstack-query @rspc/client @tanstack/query-core @tanstack/react-query
```

`@rspc/tanstack-query` imports its types and runtime from
`@tanstack/query-core`, while framework adapters (for example
`@tanstack/react-query`) depend on it too. If your package manager resolves
two copies, the `DataTag` brand type comes from a different copy than the one
your adapter uses, and typed methods such as
`queryClient.getQueryData(utils.post.byId.queryKey({ input: { id } }))` silently lose
their result type.

Keep one copy of `@tanstack/query-core` in the tree, for example with a pnpm
override:

```json
{
  "pnpm": {
    "overrides": {
      "@tanstack/query-core": "^5.108.7"
    }
  }
}
```

Alternatively, run `pnpm dedupe` and check that
`pnpm why @tanstack/query-core` lists a single version.

## Basic usage

```ts
import { createTanstackQueryUtils } from "@rspc/tanstack-query";

const utils = createTanstackQueryUtils(client);

useQuery(utils.post.byId.queryOptions({ input: { id: 1 } }));
```

## Bind context once per identity

Pass the generated `rpc` object to the root client. It contains each procedure’s
header requirements, even on routers without single-flight reads. Regenerate
older bindings before using `withContext`.

```ts
import { contextHeader, createClient, httpTransport, withContext } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";

import { rpc, type Procedures } from "./bindings";

const root = createClient<Procedures>({ ...rpc, transport: httpTransport({ url: "/rspc" }) });
const workosAuth = contextHeader("workosAuth", {
  id: JSON.stringify([userId, orgId]),
  value: async ({ signal }) => `Bearer ${await tokenFor(userId, orgId, signal)}`,
});
const session = withContext(root, { workosAuth });
const workspace = withContext(session, { organization: contextHeader("organization", orgId) });
const api = createTanstackQueryUtils(workspace);

api.public.status.queryKey(); // identical to the root key
api.me.session.queryOptions(); // only workosAuth
api.catalog.list.queryOptions({ context: { workosAuth: null } }); // anonymous
api.projects.list.queryOptions(); // both headers
const create = useMutation(api.projects.create.mutationOptions());
const onSave = (name: string) => create.mutate({ input: { name } });
```

Each view snapshots its bindings and shares the transport and write tracking
with its siblings. Later bindings and call overrides win. An `undefined` entry
inherits the previous value. A nullable binding satisfies only procedures that
allow absence. Pass any missing keys in `context`. Use `skipToken` while loading.
Path filters still span all identities. Keep `.at()` descriptors on the same
view as `.execute()`.

Use only nonsecret IDs. The application’s `tokenFor` must resolve a fresh token
for the captured account and organization on every attempt and reject if that
owner is no longer available. An ambient getter that silently follows a login
switch can send a queued write as the wrong user. Both TanStack Query cache
keys and single-flight refresh compatibility match by canonical public `id`, so
recreating `contextHeader(...)` closures across React renders keeps single-flight
working, while distinct permission scopes must use distinct public `id`s (for
example `"alice:admin"` vs `"alice:viewer"`). In React, memoize the view and use
`createRspcContext<Procedures, typeof bindings>()` for a provider with those bindings.
For SSR, derive a view and create a fresh `QueryClient` per request. Recreate
providers locally with matching IDs to hydrate query data.

Query options capture the JSON input, context providers and per-call transport
overrides when you build them. Rebuild the options to change any of these.
Each fetch still resolves fresh provider values with its own abort signal.
Use the returned `queryKey` for lookups to reuse the same prepared input.

## Wire codecs and hydration

Declare conversions on the client by procedure path. The
[Axum example](../../integrations/axum/examples/e2e_server.rs) uses
`#[serde(try_from = "String", into = "String")]` on a Rust `WideId(u64)`.
Its JSON value is a canonical decimal string. The application uses a
`bigint`, including for IDs above `Number.MAX_SAFE_INTEGER`.

```ts
import { createClient, httpTransport, type ProcedureCodecs, u64 } from "@rspc/client";

import { manifest, type Procedures } from "./bindings";

const id = { input: u64, output: u64 };
const codecs = { wide: { get: id, write: id } } satisfies ProcedureCodecs<Procedures>;
const client = createClient({ transport: httpTransport({ url: "/rspc" }), manifest, codecs });
const value = await client.wide.get.query(9007199254740993n);
```

Rust generates the wire types. Declare the conversions in TypeScript with
one key per path segment. Use `satisfies` so inference preserves the
application types. A `WireCodec<T, Wire>` has a pure `encode(value: T): Wire`
and a `decode(wire: Wire): T` that must check received values at runtime.
Inputs use `encode`. Outputs, subscription items, `error` and
`middlewareError` use `decode`. For records, compose conversions only at
declared fields. Unconfigured values pass through, including date-like strings.

Keys and refresh offers use wire inputs. Each inline
result uses the target query's decoder. A bad slot becomes `undefined` in
`.execute()` and leaves the query eligible for normal refetch. The write
still succeeds. A malformed required result raises `RspcTransportError`.

The live cache contains decoded data. Before JSON persistence, scope the
snapshot to results with a common codec. For a cache of successful
`wide.get` queries only, use TanStack's matching hooks.

```ts
const snapshot = dehydrate(cache, {
  serializeData: u64.encode,
  shouldDehydrateMutation: () => false,
});
hydrate(restored, JSON.parse(JSON.stringify(snapshot)), {
  defaultOptions: { deserializeData: u64.decode },
});
```

For mixed caches, filter with `shouldDehydrateQuery` and store each result
shape separately, or provide a serializer for the complete cache. Infinite
pages and stream accumulators need codecs for their full cached shapes.
Keep a distinct cache namespace for incompatible application types.

## Mutation invalidation

Use `useMutation(utils.post.update.mutationOptions())` as usual. With
`@tanstack/query-core` 5.108.7 or later in v5, the mutation supplies its
`QueryClient` to rspc. Enable `freshness()` on `createTanstackQueryUtils` (or
`RspcProvider`) so rspc reconciles the server's `change` tags and evictions
before your `onSuccess` runs. Calling `mutationFn` directly without the
TanStack mutation context skips this integration.

- With `freshness()`, queries match `change.tags` and `change.evict` via
  hierarchical tag prefixes (combining static `rpc.freshness` metadata with
  runtime `fresh.tags`). Evicted entries are purged immediately from inactive
  cache and cleared on mounted observers. Without `freshness()`, a mutation
  carrying a `change` envelope falls back safely to conservative namespace
  invalidation/eviction under the same `baseKey`.
- Only entries under the same `baseKey` qualify. Use distinct base keys for
  different APIs sharing a cache. Public queries are shared. Each context ID
  on a scoped query must be present and equal on the mutation. For example,
  a mutation carrying only `auth` skips a query scoped by both `auth` and
  `tenant`, even when `tenant` is explicitly `null`.
- rspc replaces matching in-flight reads immediately, including imperative
  loaders without observers. A pending `fetchQuery` follows the replacement.
  The minimum supported query-core version handles consecutive replacements
  when writes overlap. Other inactive entries stay stale. Eligible active
  queries refetch with their own providers before `onSuccess`. A refresh
  error leaves the mutation successful. See
  [advanced cache patterns](../../docs/advanced-cache-patterns.md) for
  create → navigate and multi-tenant logout guidance.
- Mutation keys include all public IDs bound to the issuing view, even when a
  procedure sends fewer headers. Overrides in mutation
  variables affect dispatch and invalidation. Use a distinct view to give a
  different owner its own mutation key. A paused write can run only through
  its original view, operation and headers object. Vue Query can copy options
  safely. A JSON round trip loses proof of ownership, so restored writes fail
  even with matching IDs or broad defaults. Keep headers and variables immutable.
  Sign-out, cache eviction and dropping queued writes are application policy.
  Persist writes only under an explicit application policy that stores encoded
  input, operation version and exact owner, then verifies them against locally
  rebuilt providers before issuing a new call. A shared client cannot detect
  changes in ambient cookies.
- The raw client preserves exceptions from context providers. The TanStack
  adapter wraps local unary failures in `RspcTransportError` with the original
  exception as `cause`. Cancellation and existing rspc errors pass through.
- Failed calls through `mutationOptions()` reject with a fresh
  `RspcMutationError` (`RspcError & { readonly write: "rejected" | "unknown" }`).
  Check `err.write === "rejected"` in `retry` or `onError` to retry only writes
  guaranteed never to have run on the server, while reconciling `"unknown"`
  writes (such as timeouts, dropped sockets, or domain/500 errors) after SFM,
  invalidation, eviction, and lost-ack recovery have run.

### Single-flight mutations

Both sides opt in. Enable `.single_flight(true)` on the Rust router and
pass the generated `rpc` metadata to `createClient`. The metadata describes
eligible paths. Automatic offers stay off until you enable them on the
adapter or React's `RspcProvider`.

```ts
import { freshness } from "@rspc/tanstack-query/freshness";

const client = createClient<Procedures>({ transport, ...rpc });
const api = createTanstackQueryUtils(client, {
  freshness: freshness({
    singleFlight: { maxCandidates: 12, maxReads: 6, timeoutMs: 150 },
  }),
});
```

Use `freshness({ singleFlight: true })` to accept the server defaults. Each client limit
is optional and also works on the plain client's `.execute()` call with
`refresh`. A zero value disables offers. Use non-negative safe integers.

| Client option   | What it controls                                                                                             |
| --------------- | ------------------------------------------------------------------------------------------------------------ |
| `maxCandidates` | How many inputs the client offers, newest data first in TanStack. The protocol allows up to 32 within 8 KiB. |
| `maxReads`      | How many eligible matches the server attempts after matching `change.tags` and removing duplicates.          |
| `timeoutMs`     | How long to spend on all optional reads after the write, excluding the write and fallback refetches.         |

The server can configure its own limits. For example, with procedures
enabled via `.single_flight(true)` on the Rust router, configure Axum as follows.

```rust
use rspc_axum::{Endpoint, SingleFlight};
use std::time::Duration;

let app = Endpoint::new(procedures, ctx)
    .single_flight(
        SingleFlight::new()
            .max_reads(16)
            .concurrency(4)
            .max_concurrent_reads(48)
            .timeout(Duration::from_millis(250))
            .response_limit(512 * 1024),
    )
    .mount("/rspc");
```

With those settings the client sends up to 12 inputs. Axum attempts up
to six matching reads in 150 ms. It runs up to four at once for this
write and up to 48 across the endpoint. Client limits can only lower
server limits. Axum defaults to 32 matches, two concurrent reads per
write, 64 per endpoint, 100 ms total and 256 KiB of extra response data.
The full response still has to fit the mutation's own byte limit.

For example, a page might show ten queries. If completing a todo affects
only the open list and one detail, Axum can return both with the save,
even if they were last in the request. The limit applies after matching.
Successful data updates the cache before `onSuccess`. TanStack refetches
any other affected active queries as usual.

For an unexpected refetch, inspect the mutation POST in the browser's
Network panel. If the query is missing from `refresh`, check the generated
manifest, both sides' opt-ins and the client limits. If the query was
offered, enable `rspc::single_flight=debug` in Axum's tracing filter.
Events give a reason and, when available, a trace ID and an index into
`refresh`. For example, `no-match` means no offer matched the write's
`change` tags. `included` means Axum returned a result in `refreshed`. The client
can still discard it if the cache changed during the write.

Eligible inputs such as search terms can appear in an unrelated mutation's
POST body and in any logs that record that body. Use `singleFlight: false`
on `queryOptions` to exclude sensitive inputs or slow queries. If a read times out,
TanStack can start it again as an ordinary refetch. You can also opt out
on `createTanstackQueryUtils` or `mutationOptions`.
The adapter skips method overrides, custom headers, static, inactive and
pending queries. Empty `rspc: {}` and empty headers are fine. Overlapping
writes and edits made while waiting trigger ordinary invalidation. The
adapter exempts mutations explicitly listed as non-invalidating by the
generated bindings. Opting out of SFM alone grants no exemption.

For authenticated queries, single-flight compatibility follows the exact same
canonical public `id` contract as TanStack Query cache keys (matching each
declared context header key and its public `id`, including explicit `null` vs
absent, on the same client root and `baseKey`). Recreating
`contextHeader(key, { id, value })` in React (for example when Clerk returns a
new `getToken` reference) never breaks single-flight refresh; distinct
permission scopes must use distinct public `id`s (such as `"alice:admin"` vs
`"alice:viewer"`), as in the [Clerk example](../../examples/auth-clerk/web/src/App.tsx).
Matching explicit `null` values also work.

Axum [clones the extracted root context](../../docs/execution-0.5.md#authentication) for each read. Each query
runs its own middleware on the mutation request's headers. Disable the
optimization for credential changes and reads from lagging replicas.
See the [todo example](../../examples/invalidation) and [protocol](../../PROTOCOL.md#single-flight-mutations).

### Post-create result reads (`.fromResult()`)

Warm single-flight refreshes automatically cover queries already in `QueryCache`
(such as `todos.list`). For **create → navigate** flows where the destination
query (`todos.byId(id)`) is still cold and its ID isn't known until the
mutation finishes, pass `.fromResult(...)` offers to `mutationOptions({ refresh })`:

```tsx
const createTodo = useMutation(
  api.todos.create.mutationOptions({
    // Prepended ahead of auto-collected warm offers (e.g. `todos.list`).
    // Supports 0–4 nested wire member names:
    // - `.fromResult()`             when the mutation returns a bare scalar ID
    // - `.fromResult("id")`         when the mutation returns `{ id }`
    // - `.fromResult("todo", "id")` when the mutation returns `{ todo: { id } }`
    refresh: [client.todos.byId.fromResult("id")],
    onSuccess: ({ id }) => navigate(`/todos/${id}`),
  }),
);
```

- **How it works:** After `todos.create` commits, the server extracts the
  bounded scalar (a JSON string ≤ 258 raw JSON bytes including quotes, or a
  canonical safe integer `|n| < 2^53`) from the mutation's wire result, runs
  `todos.byId(id)` through its normal middleware/authorization path in the same
  `POST`, and echoes `input` alongside `data` and `fresh` metadata (`rev`,
  `tags`, `etag`, `maxAgeMs`). Before `onSuccess` fires, `@rspc/tanstack-query`
  atomically seeds the cold `QueryCache` entry via `queryCache.build(...)` (or
  routes through the warm deduplication path if `todos.byId(id)` is already
  cached).
- **Zero navigation GETs:** Configure `staleTime: Infinity` (or `staleTime > 0`
  / server `max_age`) and a non-zero `gcTime` on your queries so the mounted
  `<TodoDetail id={id} />` renders straight from the seeded entry without a
  mount-time refetch. Overlapping tracked mutations skip inline offers and fall
  back safely to normal invalidation/refetch.
- **Logout contract:** Always clear sessions with `queryClient.clear()` (which
  removes in-flight mutations from `MutationCache`). Any in-flight `.fromResult()`
  mutation cleared before or during the request is blocked from cold-inserting
  stale or cross-tenant data (`clear()` does not cancel the underlying HTTP
  write). Note that `removeQueries()`, `resetQueries()`, and
  `queryCache.clear()` do not remove entries from `MutationCache` and therefore
  do not cancel a pending cold seed.
- **Direct `@rspc/client`:** `client.todos.create.execute(input, { refresh: [client.todos.byId.fromResult("id")] })`
  works out of the box with no TanStack Query patch.

#### Temporary `@tanstack/query-core` patch requirement

In `@rspc/tanstack-query`, cold-seeding via `mutationOptions({ refresh })` is
**runtime-gated** on `@tanstack/query-core` exposing `mutationId: number` on
`MutationFunctionContext`. Without `ctx.mutationId`, a `mutationFn` cannot
unambiguously distinguish an in-flight mutation cleared by `queryClient.clear()`
during an `async onMutate` from a subsequent identical mutation, which would
risk leaking pre-logout data into a newly signed-in user's cache.

- **Unpatched `@tanstack/query-core`:** `mutationOptions({ refresh: [...] })`
  fails fast with a `TypeError` (normal mutations and automatic warm
  single-flight refreshes are unaffected).
- **Patched `@tanstack/query-core` (or a future upstream release):** the runtime
  gate detects `ctx.mutationId` automatically and enables `.fromResult()` with
  no extra configuration.

Upstream proposal: [TanStack/query#12870](https://github.com/TanStack/query/discussions/12870)
· rspc tracking issue: [specta-rs/rspc#411](https://github.com/specta-rs/rspc/issues/411).

Until upstream ships `ctx.mutationId`, apply the 1-line runtime patch to
`@tanstack/query-core` using `pnpm patch @tanstack/query-core` (or
`patch-package`). In `build/modern/mutation.js` (and `build/modern/mutation.cjs`
if you use CJS, `build/legacy/mutation.{js,cjs}` for legacy bundlers, or
`src/mutation.ts` for React Native / Metro):

```diff
 		const mutationFnContext = {
 			client: this.#client,
 			meta: this.options.meta,
-			mutationKey: this.options.mutationKey
+			mutationKey: this.options.mutationKey,
+			mutationId: this.mutationId
 		};
```

_(In `build/legacy/mutation.{js,cjs}`, `client` uses a private-field helper,
while `this.mutationId` is still a plain property — the same
`mutationId: this.mutationId` line works identically. You do not need to patch
hashed `.d.ts` files.)_

Once upstream `@tanstack/query-core` exposes `mutationId`, simply remove the
patch and upgrade `@tanstack/query-core`.

## Optimistic UI

rspc's `mutationFn` resolves only after the reads its write made stale have
caught up, so a mutation stays `pending` in TanStack's mutation cache until
authoritative data has landed. A pending view shows your query data with the
pending writes already applied. Nothing is written to the query cache, so
there is nothing to roll back by hand.

```tsx
import { usePendingView } from "@rspc/tanstack-query/react";
import { useMutation, useQuery } from "@tanstack/react-query";

function TodoList() {
  const list = useQuery(api.todos.list.queryOptions());
  const create = useMutation(api.todos.create.mutationOptions());
  const toggle = useMutation(api.todos.toggle.mutationOptions());
  const remove = useMutation(api.todos.remove.mutationOptions());

  const todos = usePendingView(list.data, [
    [
      api.todos.create,
      (todos, { input, seq }) => [...todos, { id: -seq, title: input.title, done: false }],
    ],
    [
      api.todos.toggle,
      (todos, { input }) => todos.map((t) => (t.id === input.id ? { ...t, done: input.done } : t)),
    ],
    [api.todos.remove, (todos, { input }) => todos.filter((t) => t.id !== input.id)],
  ]);

  return todos?.map((todo) => <Todo key={todo.id} todo={todo} />);
}
```

In Solid 2, `createPendingView` takes accessors and returns one. Pass the
`QueryClient` as the other Solid helpers do.

```tsx
import { createPendingView } from "@rspc/tanstack-query/solid";
import { useQuery, useQueryClient } from "@tanstack/solid-query";

const queryClient = useQueryClient();
const list = useQuery(() => api.todos.list.queryOptions());
const todos = createPendingView(
  () => list.data,
  () => [
    [
      api.todos.create,
      (todos, { input, seq }) => [...todos, { id: -seq, title: input.title, done: false }],
    ],
    [api.todos.remove, (todos, { input }) => todos.filter((t) => t.id !== input.id)],
  ],
  () => ({ queryClient }),
);
```

- **Rules.** Each rule pairs a mutation procedure with a reducer for one of
  its pending calls. List every procedure that shows up in the same data. Calls
  apply in the order they were submitted, across all rules. The reducer's data
  and the call's `input` are inferred. It also receives `seq`, the submission
  order, which is unique and makes a temporary key, `paused` for a call that is
  offline or waiting in a `scope`, and `submittedAt`.
- **Data.** Pass whatever you render: a detail, a list, an `InfiniteData`, or
  the result of `select`. While the data is `undefined` the view is too. Pass
  `list.data ?? []` to show writes before the first load. For an infinite list
  either reduce over `pages` or flatten them with `select` and reuse the rules
  of a plain list.
- **Handoff.** A mutation waits for its slowest read and then for your
  `onSuccess`, so one query often has the new data long before its mutation
  settles. Each view stops applying a call when its own data reflects it: the
  first different data after the write is over. A reducer can therefore append
  a row or add one to a count without ever showing it twice. A rejected call is
  rolled back when its mutation fails. If the reply is lost after the server
  committed, the recovery read brings the result before the mutation rejects.
- **What the server must do.** The data has to catch up before the mutation
  settles. That holds when the write returns a `change` receipt, with or
  without `freshness()`, or when `onSuccess` returns
  `queryClient.invalidateQueries(...)`. Otherwise the call disappears when the
  mutation settles and comes back with the next refetch.
- **Identity.** A view shows only the calls issued through its own
  `withContext` identity, matched by value across recreated views and token
  rotations. Calls with a per-call `context`, a wrapped `mutationFn` or a
  custom `mutationKey` are not shown.
- **Overlapping writes.** Put writes to the same entity in one TanStack
  `scope: { id }`: each lands before the next one is sent, and the view moves
  from one to the next without a gap. A read that overlaps an unscoped write
  still in flight may or may not contain it, so that write can show twice until
  its own read lands, unless its reducer is idempotent.
- **Stable output.** The view is the data itself while nothing applies. Rows a
  reducer leaves alone, or rebuilds unchanged, keep their identity.
- **Solid.** All three arguments are tracked, so `rules` can read an accessor
  for a changing client view. The view shows a call at once when `mutate` runs
  inside an `action`, and works with data that is a store.

The [optimistic todos example](../../examples/optimistic-todos) runs one app
in React and in Solid and checks every state the page goes through.

### `pending()`

For Vue, Svelte, or a presentation that is not a fold over query data, pass
`pending()` to TanStack's `useMutationState`. It selects the same pending calls
as a discriminated union.

```tsx
import { pending } from "@rspc/tanstack-query";
import { useMutationState } from "@tanstack/react-query";

const intents = useMutationState(pending({ toggle: api.todos.toggle, rename: api.todos.rename }));
const saving = intents.some((intent) => intent.kind === "rename" && !intent.paused);
```

A fold over these intents has no handoff: a call keeps applying until its
mutation settles, on top of data that may already contain it. Use idempotent
reducers there, such as `{ id, done }` instead of a blind toggle.

### Settlement

`mutationFn` holds the mutation in `status: "pending"` until every matched
active query finishes its inline single-flight update or reconciliation
refetch. Eviction-triggered refetches clear the cache immediately and refetch
in the background without blocking settlement. On an unanswered failure
(socket drop, timeout, or HTTP 500 without a `change` receipt), tracked
mutations trigger a single first-attempt recovery refetch of compatible queries
under the same `baseKey` and context IDs, and hold the rejection until each
matched read settles, fails once, or pauses. Answered `domain` (422) and
`middleware` (401) errors without a `change` receipt issue zero refetches. If
an active read pauses offline, or fails on an uncertain write, it releases
independently, so queued `scope` mutations never deadlock on reconnect and
healthy sibling reads still finish before settlement.

## Infinite query keys

Use `infiniteQueryOptions(options).queryKey` or
`infiniteQueryKey({ input: buildInput, initialPageParam })` for exact
lookups. Both the initial page parameter and its built input participate
in identity. Use page parameters that round-trip through JSON. The builder
runs once for the initial parameter when you build the options. Keep it
deterministic for later pages. When two pagers start identically but fetch
different pages, pass a distinct stable `pagerKey` string to each pager's
options and exact key helper. The form
`infiniteQueryKey({ input: firstInput })` is a partial filter across pagers.

## Streamed Subscriptions (`streamedQueryOptions`)

Subscriptions can stream Server-Sent Events straight into TanStack Query cache via `experimental_streamedQuery`:

```ts
// Default: accumulates streamed chunks into `TOutput[]`
const { data } = useQuery(utils.events.ticks.streamedQueryOptions({ input: 5 }));

// Custom reducer: fold chunks into any accumulated shape
const { data: total } = useQuery(
  utils.events.ticks.streamedQueryOptions({
    input: 5,
    reducerKey: "sum-v1-seed-0",
    initialValue: 0,
    reducer: (acc, chunk) => acc + chunk,
    refetchMode: "reset",
  }),
);
```

Custom reducers require a stable, nonempty `reducerKey`. Include any seed,
configuration and version that change the meaning of the accumulator. Read
the typed value with the returned `options.queryKey`. The standalone
`streamedQueryKey` selects default array history. Refetch modes still share
the same accumulator. Old keys miss on hydration so that incompatible stored
values cannot be reused.

The adapter consumes the [client iterator](../../README.md#subscriptions).
HTTP reads on demand. Push transports buffer up to 1,024 undelivered items
and cancel with a transport error on overflow. Default history still retains
every consumed item. Use a reducer to bound the cached result on long-lived
streams.

## Inferring procedure types

`inferInput`, `inferOutput` and `inferError` read types straight off the utils,
so components don't need to import `Procedures`:

```ts
import type { inferError, inferInput, inferOutput } from "@rspc/tanstack-query";

type NewUser = inferInput<typeof utils.users.create>;
type User = inferOutput<typeof utils.users.byId>;
type UserError = inferError<typeof utils.users.byId>; // the RspcError TanStack Query reports
```

## Subscription hooks

`streamedQueryOptions` is the right choice when the stream should live in the
query cache. To consume a subscription in a single component, use
`useSubscription` (React) or `createSubscription` (Solid 2). Like Solid 2 itself,
`@rspc/tanstack-query/solid` is ESM-only. The hooks return the
latest value, the error and a status of `idle`, `connecting`, `active`,
`complete` or `error`.

```tsx
import { useSubscription } from "@rspc/tanstack-query/react";

const pings = useSubscription(utils.pings, {
  input: 10,
  onData: (value) => console.log(value),
});
```

```tsx
import { createSubscription } from "@rspc/tanstack-query/solid";

const pings = createSubscription(utils.pings, () => (enabled() ? { input: 10 } : skipToken));
```

Pass `skipToken` to stay disconnected. The stream reopens when the input or
context IDs change, or when the root client changes. A new provider with the
same ID takes effect on the next connection. In Solid, pass an accessor such as
`createSubscription(() => api().pings, () => ({ input: 10 }))` for changing views.
The stream closes on unmount or when the Solid owner is disposed. Pass `skipToken` and then
the options again for a manual retry. The hooks own cancellation and don't
take a `signal`.
Callbacks always see the latest values without reopening the stream. If a
callback throws, the error is passed to `reportError` and the stream stays open. Read
`createSubscription`'s result as `pings.data`; destructuring it loses
reactivity.

### Reconnecting subscriptions

React and Solid reconnect on connection failure, interrupted reads, unexpected
EOF or `Unavailable`. Other errors and clean completion stop the stream by
default. The raw client never reconnects. Set `reconnect: false` to opt out.

Each attempt resolves fresh credentials. The delay starts at one second,
doubles with jitter up to 30 seconds and resets on data. Skipping, switching
streams or disposing cancels pending retries. The last value stays visible
during backoff. Events can repeat or go missing, so refresh a snapshot when
continuity matters.

A custom policy runs after each error or completion callback. It receives
the zero-based attempt and error (`null` on completion). Return a delay in
milliseconds or `false` to stop.

```ts
useSubscription(utils.notifications, {
  input: null,
  reconnect: (attempt, error) =>
    error?.kind === "transport" && error.reconnectable && attempt < 3 ? 5000 : false,
});
```

## React Context (`@rspc/tanstack-query/react`)

For React applications and SSR frameworks, `@rspc/tanstack-query/react` exports
`createRspcContext` (marked `"use client"` so the core `@rspc/tanstack-query`
entry stays Server Component safe).

```tsx
"use client";

import { createRspcContext } from "@rspc/tanstack-query/react";

import type { Procedures } from "./bindings";

export const { RspcProvider, useRspc, useRspcClient } = createRspcContext<Procedures>();
```

Wrap your app in `<QueryClientProvider>` and `<RspcProvider client={client}>`,
then read the memoized query helpers or raw client anywhere in the tree:

```tsx
"use client";

import { useQuery } from "@tanstack/react-query";

import { useRspc } from "./rspc/client";

export function UserProfile({ id }: { id: number }) {
  const rspc = useRspc();
  const { data } = useQuery(rspc.users.byId.queryOptions({ input: { id } }));
  return <p>{data?.name}</p>;
}
```

## Next.js App Router / RSC prefetch

Keep your client factory and `makeQueryClient` in a shared isomorphic module,
use `React.cache()` on the server so each request gets its own `QueryClient` and
`Client`, and dehydrate into `<HydrationBoundary>`:

```ts
// src/rspc/server.ts (Server Component module — no "use client")
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { cache } from "react";

import { createRspcClient, makeQueryClient } from "./shared";

export const getQueryClient = cache(makeQueryClient);
export const getServerRspc = cache(() =>
  createTanstackQueryUtils(
    createRspcClient({
      url: "http://127.0.0.1:4000/rspc",
      // Next.js caches server-side GET fetches unless told not to.
      fetch: (input, init) => fetch(input, { ...init, cache: "no-store" }),
    }),
  ),
);
```

> [!WARNING]
> Always pass `cache: "no-store"` in the server transport. Queries are `GET`
> requests. In Next.js 14 the App Router stores server `fetch` responses in its
> Data Cache by default and ignores the `Cache-Control: no-store` that rspc
> sends. Unless the route already renders dynamically, `prefetchQuery` keeps
> returning the first response, even after a mutation. Switching queries to
> `POST` does not opt out. Next.js 15 and later no longer cache at request
> time, but a page prerendered at build time still contains the build-time
> response. The browser transport needs no change.

```tsx
// app/page.tsx (Server Component)
import { dehydrate, HydrationBoundary } from "@tanstack/react-query";

import { getQueryClient, getServerRspc } from "../src/rspc/server";
import { UserProfile } from "./user-profile";

export default async function Page() {
  const queryClient = getQueryClient();
  const rspc = getServerRspc();

  await queryClient.prefetchQuery(rspc.users.byId.queryOptions({ input: { id: 1 } }));

  return (
    <HydrationBoundary state={dehydrate(queryClient)}>
      <UserProfile id={1} />
    </HydrationBoundary>
  );
}
```

See `examples/nextjs` for a complete App Router example.
