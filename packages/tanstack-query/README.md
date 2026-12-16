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

## Mutation invalidation

Use `useMutation(utils.post.update.mutationOptions())` as usual. With
`@tanstack/query-core` 5.108.7 or later in v5, the mutation supplies its
`QueryClient` to rspc. The HTTP transport delivers the server's invalidation
hints before your `onSuccess` runs. Calling `mutationFn` directly without the
TanStack mutation context skips this integration.

- An exact hint selects an ordinary query by its full path and JSON input.
  A whole-query hint includes all ordinary and infinite variants at that path.
  Neither affects descendants, skipped queries or streams.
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
  error leaves the mutation successful.
- Keep the original client, generated mutation key and any per-call headers
  object for paused writes. Vue Query can copy the options safely. A JSON
  round trip loses the key’s in-memory ownership, so restored writes are
  rejected. Changing the client or headers reference also blocks replay.
  Treat header objects as immutable. For account changes use a separate
  client and cache per account, and ensure credential providers
  reject after their owner changes. A shared client cannot detect a change
  in ambient cookies.
- The raw client preserves exceptions from context providers. The TanStack
  adapter wraps local unary failures in `RspcTransportError` with the original
  exception as `cause`. Cancellation and existing rspc errors pass through.

### Single-flight mutations

Both sides opt in. Enable `.single_flight(true)` on the Rust router and
pass the generated `rpc` metadata to `createClient`. The metadata describes
eligible paths. Automatic offers stay off until you enable them on the
adapter or React's `RspcProvider`.

```ts
const client = createClient<Procedures>({ transport, ...rpc });
const api = createTanstackQueryUtils(client, {
  singleFlight: { maxCandidates: 12, maxReads: 6, timeoutMs: 150 },
});
```

Use `singleFlight: true` to accept the server defaults. Each client limit
is optional and also works on the plain client's `.execute()` call with
`refresh`. A zero value disables offers. Use non-negative safe integers.

| Client option | What it controls |
| --- | --- |
| `maxCandidates` | How many inputs the client offers, newest data first in TanStack. The protocol allows up to 32 within 8 KiB. |
| `maxReads` | How many eligible matches the server attempts after checking hints and removing duplicates. |
| `timeoutMs` | How long to spend on all optional reads after the write, excluding the write and fallback refetches. |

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
hints. `included` means Axum returned a result in `refreshed`. The client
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

For authenticated queries, create the `contextHeader(...)` provider once
per signed-in scope and share it between the query and the mutation, as
in the [Clerk example](../../examples/auth-clerk/web/src/App.tsx).
Two providers with the same account ID can have different permissions.
If you construct them separately, TanStack refetches with the query's
own provider. Matching explicit `null` values also work.

Axum [clones the extracted root context](../../docs/execution-0.5.md#authentication) for each read. Each query
runs its own middleware on the mutation request's headers. Disable the
optimization for credential changes and reads from lagging replicas.
See the [todo example](../../examples/invalidation) and [protocol](../../PROTOCOL.md#single-flight-mutations).

## Infinite query keys

Use `infiniteQueryOptions(options).queryKey` or
`infiniteQueryKey({ input: buildInput, initialPageParam })` for exact
lookups. Both the initial page parameter and its built input participate
in identity. Keep both JSON-serializable. The form
`infiniteQueryKey({ input: firstInput })` is a partial filter across pagers.

## Streamed Subscriptions (`streamedQueryOptions`)

Subscriptions can stream Server-Sent Events straight into TanStack Query cache via `experimental_streamedQuery`:

```ts
// Default: accumulates streamed chunks into `TOutput[]`
const { data } = useQuery(
	utils.events.ticks.streamedQueryOptions({ input: 5 }),
);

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

The adapter buffers up to 1,024 undelivered items. On overflow it cancels
the subscription and reports a transport error. This bounds pending delivery
only. Default history still retains every consumed item. Use a reducer for
long-lived streams where the retained result must stay bounded.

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

const pings = createSubscription(utils.pings, () =>
	enabled() ? { input: 10 } : skipToken,
);
```

Pass `skipToken` to stay disconnected. The stream reopens when the input or
context IDs change, or when `useSubscription` is given a different client. It
closes on unmount or when the Solid owner is disposed. Pass `skipToken` and then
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
        error?.kind === "transport" && error.reconnectable && attempt < 3
            ? 5000
            : false,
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

export const { RspcProvider, useRspc, useRspcClient } =
	createRspcContext<Procedures>();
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
	createTanstackQueryUtils(createRspcClient()),
);
```

```tsx
// app/page.tsx (Server Component)
import { dehydrate, HydrationBoundary } from "@tanstack/react-query";
import { getQueryClient, getServerRspc } from "../src/rspc/server";
import { UserProfile } from "./user-profile";

export default async function Page() {
	const queryClient = getQueryClient();
	const rspc = getServerRspc();

	await queryClient.prefetchQuery(
		rspc.users.byId.queryOptions({ input: { id: 1 } }),
	);

	return (
		<HydrationBoundary state={dehydrate(queryClient)}>
			<UserProfile id={1} />
		</HydrationBoundary>
	);
}
```

See `examples/nextjs` for a complete App Router example.
