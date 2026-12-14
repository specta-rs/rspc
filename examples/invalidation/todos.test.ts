import { createClient, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import {
	MutationObserver,
	QueryClient,
	QueryObserver,
} from "@tanstack/query-core";
import { expect, it } from "vitest";
import { setupRustServer } from "../../packages/client/test/rust-server";
import { rpc, type Procedures } from "./bindings";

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
	const requests: string[] = [];
	const client = createClient<Procedures>({
		...rpc,
		transport: httpTransport({
			url,
			fetch: async (target, init) => {
				requests.push(`${init?.method} ${target}`);
				return fetch(target, init);
			},
		}),
	});
	const { todos } = createTanstackQueryUtils(client, {
		singleFlight: { maxCandidates: 8, maxReads: 1, timeoutMs: 150 },
	});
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
		requests.length = 0;
		await complete.mutate({ input: 1 });
		expect(requests).toEqual([`POST ${url}/todos.complete`]);

		// get.at(1) refreshed todo 1 and left todo 2 fresh.
		expect(cache.getQueryData(first.queryKey)).toEqual({ id: 1, done: true });
		expect(cache.getQueryState(second.queryKey)?.isInvalidated).toBe(false);

		// list.reference() marked both filters stale. Each refreshes on its next read.
		expect(cache.getQueryState(open.queryKey)?.isInvalidated).toBe(true);
		expect(cache.getQueryState(done.queryKey)?.isInvalidated).toBe(true);
		expect(await cache.fetchQuery(open)).toEqual([{ id: 2, done: false }]);
		expect(await cache.fetchQuery(done)).toEqual([{ id: 1, done: true }]);
	} finally {
		unsubscribe();
	}

	// Only the open filter is mounted. A family hint covers it and the
	// inactive completed list, while the detail receives an exact hint.
	const stop = new QueryObserver(cache, open).subscribe(() => {});
	try {
		requests.length = 0;
		await new MutationObserver(cache, todos.complete.mutationOptions()).mutate({
			input: 2,
		});
		expect(requests).toEqual([`POST ${url}/todos.complete`]);
		expect(cache.getQueryData(open.queryKey)).toEqual([]);
		expect(cache.getQueryState(done.queryKey)?.isInvalidated).toBe(true);
		expect(cache.getQueryState(second.queryKey)?.isInvalidated).toBe(true);
	} finally {
		stop();
		cache.clear();
	}

	// Explicit refreshes also respect both limits. Repeating complete is idempotent.
	const refresh = [
		client.todos.get.at(1), // Unrelated to completing todo 2.
		client.todos.get.at(2),
		client.todos.list.at(false),
		client.todos.list.at(true),
	] as const;
	for (const maxReads of [1, 8]) {
		const result = await client.todos.complete.execute(2, { refresh, maxReads });
		expect(result.refreshed).toStrictEqual([
			undefined,
			{ id: 2, done: true },
			maxReads === 1 ? undefined : [],
			undefined,
		]);
		expect(result.invalidations).toHaveLength(2);
	}
});
