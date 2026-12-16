import { createClient, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { MutationObserver, QueryClient } from "@tanstack/query-core";
import { expect, it } from "vitest";
import { setupRustServer } from "../../packages/client/test/rust-server";
import { type Bucket, type Procedures, rpc } from "./collections";

let url: string;
setupRustServer({
	packageName: "example-invalidation",
	target: "--bin",
	binary: "collections",
	timeoutMs: 10_000,
	onReady: (address) => {
		url = address;
	},
});

it("moves todo 7 into an empty bucket with fewer page reads than family hints", async () => {
	const source = { project: "A", done: false };
	const destination = { project: "B", done: true };
	const buckets = [
		source,
		destination,
		{ ...source, done: true },
		{ ...destination, done: false },
	];
	for (const legacy of [false, true]) {
		let pageReads = 0;
		const client = createClient<Procedures>({
			...rpc,
			transport: httpTransport({
				url,
				fetch: async (target, init) => {
					if (target.includes("/todos.list?")) pageReads++;
					const response = await fetch(target, init);
					if (!legacy || !target.endsWith("/todos.move")) return response;
					// Old readers only see path and optional input.
					return Response.json(
						JSON.parse(await response.text(), (k, v) =>
							k === "collectionV1" ? undefined : v,
						),
					);
				},
			}),
		});
		const { todos } = createTanstackQueryUtils(client);
		const cache = new QueryClient({
			defaultOptions: { queries: { staleTime: Infinity } },
		});
		async function read(bucket: Bucket) {
			const input = (cursor: number) => ({ ...bucket, cursor });
			const count = await cache.fetchQuery(
				todos.count.queryOptions({ input: bucket }),
			);
			const pages = await Promise.all(
				[0, 2].map((cursor) =>
					cache.fetchQuery(todos.list.queryOptions({ input: input(cursor) })),
				),
			);
			const infinite = await cache.fetchInfiniteQuery({
				...todos.list.infiniteQueryOptions({
					input,
					initialPageParam: 0,
					getNextPageParam: () => 2,
				}),
				pages: 2,
			});
			expect(infinite.pages).toEqual(pages);
			expect(pages.flat()).toHaveLength(count);
			return pages.map((page) => page.map((todo) => todo.id));
		}
		const detail = todos.get.queryOptions({ input: 7 });
		expect((await cache.fetchQuery(detail)).bucket).toEqual(source);
		const empty = [[], []];
		expect(await Promise.all(buckets.map(read))).toEqual([
			[[7, 8], [9]],
			empty,
			empty,
			empty,
		]);
		pageReads = 0;
		await new MutationObserver(cache, todos.move.mutationOptions()).mutate({
			input: { id: 7, bucket: destination },
		});
		expect((await cache.fetchQuery(detail)).bucket).toEqual(destination);
		expect(await Promise.all(buckets.map(read))).toEqual([
			[[8, 9], []],
			[[7], []],
			empty,
			empty,
		]);
		expect(pageReads).toBe(legacy ? 16 : 8);
		cache.clear();

		// Restore the fixture. The unrelated first offer must not spend the read budget.
		const result = await client.todos.move.execute(
			{ id: 7, bucket: source },
			{
				refresh: [
					client.todos.list.at({ ...source, done: true, cursor: 0 }),
					client.todos.list.at({ ...destination, cursor: 0 }),
					client.todos.list.at({ ...source, cursor: 2 }),
				],
				maxReads: 2,
			},
		);
		expect(result.refreshed).toEqual([
			undefined,
			[],
			[{ id: 9, bucket: source }],
		]);
	}
});
