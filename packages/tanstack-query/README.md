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

## Optional entry points

Use the root import above for plain query and mutation options. The adapter
handles conservative invalidation without loading either optional engine.

- `@rspc/tanstack-query/freshness` supplies `freshness()` and `attachChangeFeed`.
  Live updates need a subscription-capable transport, such as
  [HTTP with SSE](../client/README.md#what-goes-into-a-browser-bundle).
- `@rspc/tanstack-query/optimistic` supplies `optimistic()`. You can enable it
  alongside freshness or on its own.
- `@rspc/tanstack-query/react` supplies `createRspcContext` and `useChangeFeed`.
- `@rspc/tanstack-query/solid` supplies `createChangeFeed` and `optimisticReads`.

Run `pnpm bundle:check` from the repository root to compare these imports.
The `tq/plain-only` row measures the adapter with `@rspc/client` external.
The other TanStack rows include the client and exclude TanStack and framework peers.

## Bind context once per identity

Pass the generated `rpc` object to the root client. It lists the context every
procedure takes. `withContext` derives a view of the utils (or of a client)
whose calls carry the values you bind:

```ts
import { createClient, httpTransport, withContext } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";

import { rpc, type Procedures } from "./bindings";

const client = createClient<Procedures>({ ...rpc, transport: httpTransport({ url: "/rspc" }) });
const api = createTanstackQueryUtils(client);

const session = withContext(api, {
  workosAuth: {
    id: JSON.stringify([userId, orgId]),
    value: ({ signal }) => tokenFor(userId, orgId, signal),
  },
});
const workspace = withContext(session, { organization: orgId });

workspace.public.status.queryKey(); // identical to the root key
workspace.me.session.queryOptions(); // only workosAuth
workspace.projects.list.queryOptions(); // both
const create = useMutation(workspace.projects.create.mutationOptions());
const onSave = (name: string) => create.mutate({ name });
```

A secret takes a provider. Its `id` goes into cache keys and its `value` runs
for every attempt. A key with `SENSITIVE = false` in Rust also takes the plain
value. What you bind says what you know:

| Binding                 | Meaning       | Optional key     | Required key  |
| ----------------------- | ------------- | ---------------- | ------------- |
| nothing                 | you forgot it | compile error    | compile error |
| `undefined`             | not known yet | waits            | waits         |
| `null`                  | known absent  | runs anonymously | stays idle    |
| provider or plain value | known         | runs             | runs          |

Auth libraries use the same three states, so one view serves a whole component.
See the [Clerk example](../../examples/auth-clerk/web/src/App.tsx).

- **Waiting.** Queries and subscriptions stay idle, and mutations reject with
  `write: "rejected"`. The query key contains `waitingFor: ["workosAuth"]`, so
  devtools show why a query does not start. A view that may wait does not
  type-check in `useSuspenseQuery`. A key that is always `null` where a
  procedure requires it is a compile error.
- **Later bindings win**, including `undefined`. A view that switches to an
  unknown workspace waits and never keeps using the previous one.
- **Query and mutation keys** contain only the IDs a procedure declares. Public
  data has one cache entry, and loading or switching an unrelated key never
  resets a mutation in flight. Pending views follow the same rule: declare the
  workspace on `projects.create` and its drafts stay in that workspace.
- **Path filters** match the identity of their view and public entries. Use the
  root utils to match every identity: `api.projects.pathFilter()`. Filters accept
  views with unbound keys, exact keys do not.
- A provider that returns no value rejects the call, also for an optional key.
  Bind `null` to call anonymously.

Use only nonsecret IDs. The application’s `tokenFor` must resolve a fresh token
for the captured account and organization on every attempt and reject if that
owner is no longer available. An ambient getter that silently follows a login
switch can send a queued write as the wrong user. Both TanStack Query cache
keys and single-flight refresh compatibility match by canonical public `id`, so
you can derive views and providers again on every render, while distinct
permission scopes must use distinct public `id`s (for example `"alice:admin"`
vs `"alice:viewer"`).
Use `createRspcContext<Procedures, { workosAuth: ContextProvider }>()` for a React
provider whose client already has bindings.
For SSR, derive a view and create a fresh `QueryClient` per request. Recreate
providers locally with matching IDs to hydrate query data.

Query options capture the JSON input, context providers and per-call transport
overrides when you build them. Rebuild the options to change any of these.
Each fetch still resolves fresh provider values with its own abort signal.
Use the returned `queryKey` for lookups to reuse the same prepared input.

To act on a tenant that is only known when the user clicks, derive the view in a
component per row, or call the client directly and reconcile with a root filter:

```ts
await withContext(client, { organization }).tenants.suspend.mutate({ reason });
await queryClient.invalidateQueries(api.tenants.pathFilter());
```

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
- A paused write resumes after re-renders as long as the client, operation,
  declared context IDs and per-call header values are equal. New objects are
  fine. It always runs through the provider that issued it, not the latest one,
  so that provider must be bound to its session: compare the active account with
  the one it was created for and return `null` if they differ. See
  `getFreshToken` in the [Clerk](../../examples/auth-clerk/web/src/clerk-auth.ts)
  and [WorkOS](../../examples/auth-workos/web/src/workos-auth.ts) examples, which
  also drop paused writes on sign-out. That remains application policy, like
  cache eviction. Vue Query can copy options safely. A JSON round trip loses
  proof of ownership, so restored writes fail even with matching IDs or broad
  defaults. Keep variables immutable.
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

### Change feeds and replay

Feeds attached through different procedure paths or public context IDs can
share a server scope. They share its replay history. Closing one feed leaves
the other feeds active.

On first attachment, an infinite query contributes the oldest certified
revision among its retained pages. As `maxPages` shifts the window, dropped
pages no longer affect that minimum (inline single-flight refreshes apply one
conservative window certificate until a subsequent per-page read). A window
with missing or incompatible page metadata has no shared revision or reusable
validators.

If changes arrive out of order, reconnect requests replay from before the
oldest gap. The client tracks up to 32 ranges and merges ranges on overflow,
so replay can repeat an eviction. When a `resync` or server epoch rotation
abandons history that might contain an eviction, healthy active queries stay
stale-while-revalidate during refetch and clear if the refetch fails or pauses,
while disabled, static, or already-errored mounted queries clear immediately.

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

The adapter only reuses an ETag for the value it certifies. A data change via
`setQueryData` or `Query.setState` suspends conditional reads until a fresh
result arrives or you roll back to the exact previous value. If an inline
result lacks freshness metadata or a synchronous subscriber replaces it,
the next read runs without the old ETag.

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
declared context key and its public `id`, including explicit `null` vs
absent, on the same client root and `baseKey`). A new provider object in React
(for example when Clerk returns a new `getToken` reference) never breaks
single-flight refresh; distinct
permission scopes must use distinct public `id`s (such as `"alice:admin"` vs
`"alice:viewer"`), as in the [Clerk example](../../examples/auth-clerk/web/src/App.tsx).
Matching explicit `null` values also work.

Axum [clones the extracted root context](../../docs/execution-0.5.md#authentication) for each read. Each query
runs its own middleware on the mutation request's headers. Disable the
optimization for credential changes and reads from lagging replicas.
See the [todo example](../../examples/invalidation) and [protocol](../../PROTOCOL.md#single-flight-mutations).
Tauri IPC refreshes inline too, with `tauriTransport({ singleFlight })`. To upload a file and
refresh what it changed, see [uploads](../../docs/http-upload.md#receipts).

## Optimistic UI

Say on a mutation what it changes, and every query shows it at once. The engine is an opt-in
import:

```ts
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { optimistic } from "@rspc/tanstack-query/optimistic";

const api = createTanstackQueryUtils(client, { optimistic: optimistic() });
```

```tsx
export const createTodo = (api: Api) =>
  api.todos.create.mutationOptions({
    optimistic: ({ input, seq }, update) => {
      update(api.todos.list, (todos) => [...todos, { id: -seq, done: false, ...input }]);
      update(api.todos.count, (n) => n + 1);
    },
  });

function TodoList() {
  const { data: todos } = useQuery(api.todos.list.queryOptions());
  const create = useMutation(createTodo(api));
  // ...
}
```

There is nothing else to write. A rejected write disappears, an accepted one is replaced by the
server's data, and neither shows twice or flashes on the way. `useQuery`, `useSuspenseQuery`,
`useInfiniteQuery`, `useSuspenseInfiniteQuery` and `useQueries` all work, with details, lists,
counts and `select`.

- **Rules.** `update(query, reducer)` changes the data of one query procedure, and
  `update.infinite(query, reducer)` its `InfiniteData`. The reducer runs for every cached input of
  the query and receives that input second: `update(api.todos.byId, (todo, id) => ...)`. `seq` is
  unique per call, so `-seq` makes a temporary numeric ID. `update` only writes. A reducer runs
  again whenever the data below it changes, so take what you need from its arguments. If a query
  returns a tuple, annotate what the reducer returns.
- **The cache stays true.** Optimistic data is never written to the query cache.
  `getQueryData()` and persisted caches contain what the server said. The projection is part of
  `queryOptions().select`, so pass your own `select` to `queryOptions({ select })`. It then
  receives the projected data. Spreading the options and replacing `select` turns the projection
  off, and a warning says so during development.
- **Opting out.** `queryOptions({ optimistic: false })` shows server data only.
- **Overlapping writes** need no TanStack `scope` and no idempotent reducers. A read that lands
  while a write is unanswered may already contain it, and nobody can tell. Such data waits: the
  query keeps its last unambiguous data with every write on top, and takes the new data in one step
  once it is known to contain them. With `freshness()` revisions, that is often
  earlier. While writes overlap without a pause, other people's changes to that query wait too.
  Each query settles on its own, so a fast list does not wait for a slow count.
- **Identity.** A write shows only in queries of the `withContext` identity it was issued under,
  whichever view the rule names. A rule that refers to the root `api` by mistake cannot reach
  another tenant's data. Rules and identity are taken when the write is submitted, and a component
  that renders again for another tenant does not change them.
- **What the server must do.** The data has to catch up. It does when the write returns a `change`
  receipt, with or without `freshness()`, or when `onSuccess` invalidates the queries. If nothing
  asks for new data, the page returns to the last server data when the mutation settles.
- **Offline and lost replies.** A paused write stays on top of whatever data arrives, because it
  is certainly not in it. If a reply is lost, the write stays until a later read shows the truth.
  Mutations restored from storage are not shown.
- **Your callbacks.** `onMutate` still runs. In React Query its return value reaches `onSuccess`,
  `onError`, and `onSettled` as usual; in `@tanstack/solid-query`, `onMutate` runs before building
  the mutation and subsequent callbacks currently receive `undefined`.
- **Server rendering.** The engine does nothing on a server.
- **Several `QueryClient`s.** `select` sees data and not its client. If two clients on one page
  share an rspc client (including hydrated clients populated with `hydrate()` or `setQueryData()`
  that have not fetched yet) and cache equal primitives such as a count, use
  `<RspcProvider optimistic={optimistic()}>`, which binds the nearest client, or one
  `optimistic({ queryClient })` per client. When an unpinned shared options object cannot identify
  its client unambiguously, rspc shows the server value and warns during development.
- **Migration from pending views.** Unlike the earlier pending-view helpers, `optimistic()` projects
  over cached query data rather than acting as a fallback before the first read, and captures rules
  at mutation submission time rather than re-tracking reactive Solid signals inside reducers.

### Solid 2

`@tanstack/solid-query` runs `mutate` inside an `action`, and Solid holds updates until it is done.
It also holds a query's data while a refetch runs. Wrap the hooks once, and writes show at once in
both cases:

```ts
import { optimisticReads } from "@rspc/tanstack-query/solid";
import * as tanstack from "@tanstack/solid-query";

export const useQuery = optimisticReads(tanstack.useQuery);
export const useInfiniteQuery = optimisticReads(tanstack.useInfiniteQuery);
export const useQueries = optimisticReads(tanstack.useQueries);
```

The hooks keep their types. Rows with an `id` that did not change keep their identity, so
`<For each={todos.data}>` keeps their elements.

The [optimistic todos example](../../examples/optimistic-todos) runs one app in React and in Solid
and checks every state the page goes through.

### `pending()`

For the process itself, such as "Saving..." or a list of queued writes, pass `pending()` to
TanStack's `useMutationState`. It selects the pending calls as a discriminated union.

```tsx
import { pending } from "@rspc/tanstack-query";
import { useMutationState } from "@tanstack/react-query";

const intents = useMutationState(pending({ create: api.todos.create, rename: api.todos.rename }));
const queued = intents.filter((intent) => intent.paused);
const isSaving = (todo: Todo) => intents.some(({ seq }) => seq === -todo.id);
```

`seq` is the number the `optimistic` rules received. Do not fold these intents into query data: a
call stays pending until its mutation settles, on top of data that may already contain it.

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

## TanStack Start

Create the `QueryClient` and the rspc client in `getRouter()`, which Start calls once per request
on the server. `createIsomorphicFn` picks the transport: the backend's address with the visitor's
cookie on the server, a same-origin route in the browser. Loaders call
`queryClient.ensureQueryData(rspc.x.queryOptions())`, and `setupRouterSsrQueryIntegration` carries
the results over. The [example](../../examples/tanstack-start) has all of it, with the proxy route
for subscriptions and a server entry that clears each visitor's cache once the page is sent.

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
