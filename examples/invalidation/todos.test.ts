import { createClient, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import {
	MutationObserver,
	QueryClient,
	QueryObserver,
} from "@tanstack/query-core";
import { expect, it } from "vitest";
import { setupRustServer } from "../../packages/client/test/rust-server";
import type { Procedures } from "./bindings";

let url: string;
setupRustServer({
	packageName: "example-invalidation",
	target: "--bin",
	binary: "example-invalidation",
	timeoutMs: 10_000,
	onReady: (address) => {
		url = address;
	},
});

it("completing a todo refreshes its detail and invalidates both lists", async () => {
	const client = createClient<Procedures>({
		transport: httpTransport({ url }),
	});
	const { todos } = createTanstackQueryUtils(client);
	// Data stays fresh until the server invalidates it.
	const cache = new QueryClient({
		defaultOptions: { queries: { staleTime: Infinity } },
	});
	const first = todos.get.queryOptions({ input: 1 });
	const second = todos.get.queryOptions({ input: 2 });
	const open = todos.list.queryOptions({ input: false });
	const done = todos.list.queryOptions({ input: true });

	await cache.fetchQuery(first);
	await cache.fetchQuery(second);
	expect(await cache.fetchQuery(open)).toHaveLength(2);
	expect(await cache.fetchQuery(done)).toEqual([]);

	// Keep only the first detail active, as if it were on screen.
	const unsubscribe = new QueryObserver(cache, first).subscribe(() => {});
	try {
		const complete = new MutationObserver(
			cache,
			todos.complete.mutationOptions(),
		);
		await complete.mutate({ input: 1 });

		// get.at(1) refetched todo 1 and left todo 2 fresh.
		expect(cache.getQueryData(first.queryKey)).toEqual({ id: 1, done: true });
		expect(cache.getQueryState(second.queryKey)?.isInvalidated).toBe(false);

		// list.reference() marked both filters stale. Each refreshes on its next read.
		expect(cache.getQueryState(open.queryKey)?.isInvalidated).toBe(true);
		expect(cache.getQueryState(done.queryKey)?.isInvalidated).toBe(true);
		expect(await cache.fetchQuery(open)).toEqual([{ id: 2, done: false }]);
		expect(await cache.fetchQuery(done)).toEqual([{ id: 1, done: true }]);
	} finally {
		unsubscribe();
		cache.clear();
	}
});
