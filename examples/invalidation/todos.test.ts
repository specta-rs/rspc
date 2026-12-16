import { createClient, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import {
	MutationObserver,
	QueryClient,
	QueryObserver,
} from "@tanstack/query-core";
import { expect, expectTypeOf, it } from "vitest";
import { setupRustServer } from "../../packages/client/test/rust-server";
import { rpc, type Procedures, type Todo } from "./bindings";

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

it("refreshes visible todos and reads a new detail by its assigned ID", async () => {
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

	// Only the server knows the next ID. The imperative caller owns this
	// value even when an unrelated detail is already cached.
	cache.setQueryData(first.queryKey, { id: 1, done: true });
	// With one read, the list consumes the budget before the named slot.
	for (const maxReads of [2, 1]) {
		requests.length = 0;
		const result = await client.todos.create.execute(null, {
			refresh: [client.todos.list.at(false), "createdDetail"],
			maxReads,
		});
		expect(requests).toEqual([`POST ${url}/todos.create`]);
		const { id } = result.data;
		expect(result.invalidations).toContainEqual({
			path: ["todos", "get"],
			input: id,
		});
		expect(result.refreshed[0]).toContainEqual({ id, done: false });
		const detail = result.refreshed[1];
		expectTypeOf(detail).toEqualTypeOf<
			{ input: number; data: Todo } | undefined
		>();
		expect(detail).toEqual(
			maxReads === 2 ? { input: id, data: { id, done: false } } : undefined,
		);
		expect(cache.getQueryData(first.queryKey)).toEqual({ id: 1, done: true });
		expect(
			cache.getQueryData(todos.get.queryOptions({ input: id }).queryKey),
		).toBeUndefined();
		if (!detail)
			expect(await client.todos.get.query(id)).toEqual({ id, done: false });
	}
	cache.clear();
});
