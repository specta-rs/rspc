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
			"@tanstack/query-core": "^5.80.0"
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
