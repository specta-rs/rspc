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
			"@tanstack/query-core": "^5.90.1"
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
`@tanstack/query-core` 5.90.1 or later in v5, the mutation supplies its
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
- rspc cancels matching pending reads, marks matches stale and waits for
  TanStack to refetch eligible active queries. Inactive entries stay stale.
  Refetches use the query's own context header providers. A refresh error
  leaves the mutation successful.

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
		initialValue: 0,
		reducer: (acc, chunk) => acc + chunk,
		refetchMode: "reset",
	}),
);
```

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
closes on unmount, or when the Solid owner is disposed. A stream that completed
or errored isn't reopened automatically. To retry with the same input, pass
`skipToken` and then the options again, or remount. The hooks don't take a
`signal`; use `skipToken` or unmount to close the stream.
Callbacks always see the latest values without reopening the stream. If a
callback throws, the error is passed to `reportError` and the stream stays open. Read
`createSubscription`'s result as `pings.data`; destructuring it loses
reactivity.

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
