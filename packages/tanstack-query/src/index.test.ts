import {
	createClient,
	type FetchLike,
	httpTransport,
	isRspcError,
	type RspcError,
} from "@rspc/client";
import {
	type InfiniteData,
	MutationObserver,
	QueryClient,
	type SkipToken,
	skipToken,
} from "@tanstack/query-core";
import {
	useInfiniteQuery,
	useMutation,
	useQuery,
	useSuspenseInfiniteQuery,
	useSuspenseQuery,
} from "@tanstack/react-query";
import { describe, expect, expectTypeOf, it, vi } from "vitest";
import { createTanstackQueryUtils } from "./index";

type AppError =
	| { code: "NotFound"; detail: { id: number } }
	| { code: "EmptyName" };

type User = { id: number; name: string };
type PostPage = { items: string[]; nextCursor: string | null };

type TestProcedures = {
	version: {
		kind: "query";
		input: null;
		output: string;
		error: AppError;
	};
	anyInput: {
		kind: "query";
		input: any;
		output: string;
		error: AppError;
	};
	unknownInput: {
		kind: "query";
		input: unknown;
		output: string;
		error: AppError;
	};
	users: {
		get: {
			kind: "query";
			input: { id: number };
			output: User;
			error: AppError;
		};
		list: {
			kind: "query";
			input: { limit: number; cursor: string | null };
			output: PostPage;
			error: AppError;
		};
		create: {
			kind: "mutation";
			input: { name: string };
			output: User;
			error: AppError;
		};
		reset: {
			kind: "mutation";
			input: null;
			output: boolean;
			error: AppError;
		};
		maybeUpdate: {
			kind: "mutation";
			input: { note: string } | null;
			output: boolean;
			error: AppError;
		};
	};
	newsletter: {
		subscribe: {
			kind: "mutation";
			input: { email: string };
			output: boolean;
			error: AppError;
		};
	};
	events: {
		ticks: {
			kind: "subscription";
			input: number;
			output: number;
			error: AppError;
		};
	};
};

function jsonResponse(body: unknown, status = 200): Response {
	return new Response(JSON.stringify(body), {
		status,
		headers: { "Content-Type": "application/json" },
	});
}

describe("@rspc/tanstack-query runtime behavior", () => {
	it("fetches, caches, tags, and invalidates queries hierarchically without affecting unrelated queries (I6)", async () => {
		let getCalls = 0;
		const fetchMock: FetchLike = async (url) => {
			if (url.endsWith("/version")) {
				return jsonResponse({ type: "ok", data: "0.5.0" });
			}
			if (url.includes("/users.get")) {
				getCalls++;
				const input = JSON.parse(
					new URL(url, "http://test").searchParams.get("input")!,
				) as { id: number };
				return jsonResponse({
					type: "ok",
					data: { id: input.id, name: `user-${input.id}-v${getCalls}` },
				});
			}
			return jsonResponse(
				{ type: "failure", code: "NotFound", message: "no" },
				404,
			);
		};

		const client = createClient<TestProcedures>({
			transport: httpTransport({ url: "http://test/rspc", fetch: fetchMock }),
		});
		const rspc = createTanstackQueryUtils(client);
		const queryClient = new QueryClient();

		// Unrelated non-rspc query in the same QueryClient
		queryClient.setQueryData(["unrelated-app-query"], "keep-fresh");

		// Null/undefined input normalize to the exact same cache key (prefixed with ["rspc"] by default)
		expect(rspc.version.queryKey()).toEqual([
			"rspc",
			"version",
			{ type: "query" },
		]);
		expect(rspc.version.queryKey(null)).toEqual([
			"rspc",
			"version",
			{ type: "query" },
		]);

		const ver = await queryClient.fetchQuery(rspc.version.queryOptions());
		expect(ver).toBe("0.5.0");
		expect(queryClient.getQueryData(rspc.version.queryKey())).toBe("0.5.0");

		const u1 = await queryClient.fetchQuery(
			rspc.users.get.queryOptions({ id: 1 }),
		);
		const u2 = await queryClient.fetchQuery(
			rspc.users.get.queryOptions({ id: 2 }),
		);
		expect(u1.name).toBe("user-1-v1");
		expect(u2.name).toBe("user-2-v2");

		// DataTag lets getQueryData/setQueryData infer User directly
		const cached1 = queryClient.getQueryData(
			rspc.users.get.queryKey({ id: 1 }),
		);
		expectTypeOf(cached1).toEqualTypeOf<User | undefined>();
		expect(cached1).toEqual(u1);

		// Invalidating `users` namespace marks BOTH users.get queries stale, not `version`
		await queryClient.invalidateQueries(rspc.users.pathFilter());
		expect(
			queryClient.getQueryState(rspc.users.get.queryKey({ id: 1 }))
				?.isInvalidated,
		).toBe(true);
		expect(
			queryClient.getQueryState(rspc.users.get.queryKey({ id: 2 }))
				?.isInvalidated,
		).toBe(true);
		expect(
			queryClient.getQueryState(rspc.version.queryKey())?.isInvalidated,
		).toBe(false);

		// I6: Root `rspc.pathFilter()` invalidates all rspc queries, NOT unrelated queries!
		await queryClient.invalidateQueries(rspc.pathFilter());
		expect(
			queryClient.getQueryState(rspc.version.queryKey())?.isInvalidated,
		).toBe(true);
		expect(
			queryClient.getQueryState(["unrelated-app-query"])?.isInvalidated,
		).toBe(false);
	});

	it("B1 & N3: allows procedures named like util methods (e.g. newsletter.subscribe) and throws on invalid calls", async () => {
		const seenUrls: string[] = [];
		const client = createClient<TestProcedures>({
			transport: httpTransport({
				url: "http://test/rspc",
				fetch: async (url) => {
					seenUrls.push(url);
					return jsonResponse({ type: "ok", data: true });
				},
			}),
		});
		const rspc = createTanstackQueryUtils(client);
		const queryClient = new QueryClient();

		const mutOpts = rspc.newsletter.subscribe.mutationOptions();
		expect(mutOpts.mutationKey).toEqual([
			"rspc",
			"newsletter",
			"subscribe",
			{ type: "mutation" },
		]);
		const observer = new MutationObserver(queryClient, mutOpts);
		expect(await observer.mutate({ email: "ada@example.com" })).toBe(true);
		expect(seenUrls).toEqual(["http://test/rspc/newsletter.subscribe"]);

		// N3: typo or non-util call throws a clear error instead of returning undefined silently
		expect(() => (rspc.users.get as any).queryOption()).toThrow(
			/Invalid @rspc\/tanstack-query call/,
		);
		expect(() => (rspc.users as any)()).toThrow(
			/Invalid @rspc\/tanstack-query call/,
		);
		expect(() => (rspc.users.list.infiniteQueryOptions as any)()).toThrow(
			/requires an options object/,
		);
	});

	it("forwards AbortSignal on query cancellation and strips rspc call options", async () => {
		let seenMethod: string | undefined;
		let seenHeader: string | null = null;
		let aborted = false;

		const client = createClient<TestProcedures>({
			transport: httpTransport({
				url: "http://test/rspc",
				fetch: async (_url, init) => {
					seenMethod = init?.method;
					seenHeader = init?.headers?.get("x-trace") ?? null;
					return await new Promise<Response>((_resolve, reject) => {
						init?.signal?.addEventListener("abort", () => {
							aborted = true;
							reject(
								init.signal?.reason ??
									new DOMException("Aborted", "AbortError"),
							);
						});
					});
				},
			}),
		});

		const rspc = createTanstackQueryUtils(client);
		const opts = rspc.version.queryOptions(undefined, {
			rspc: { method: "POST", headers: { "X-Trace": "abc" } },
			staleTime: 1000,
		});

		// `rspc` option must not leak into TanStack Query options object
		expect("rspc" in opts).toBe(false);
		expect(opts.staleTime).toBe(1000);

		const queryClient = new QueryClient();
		const pending = queryClient.fetchQuery(opts).catch(() => {});
		await new Promise((r) => setTimeout(r, 10));
		await queryClient.cancelQueries(rspc.version.queryFilter());
		await pending;

		expect(seenMethod).toBe("POST");
		expect(seenHeader).toBe("abc");
		expect(aborted).toBe(true);
	});

	it("I4 & I5: supports local and cross-realm skipToken and isolates skipped query keys from queryKey()", () => {
		const fetchMock = vi.fn<FetchLike>();
		const client = createClient<TestProcedures>({
			transport: httpTransport({ url: "http://test/rspc", fetch: fetchMock }),
		});
		const rspc = createTanstackQueryUtils(client);
		const queryClient = new QueryClient();

		const skippedQuery = rspc.users.get.queryOptions(skipToken);
		expect(skippedQuery.queryFn).toBe(skipToken);
		// I5: skipped key does NOT collide with `rspc.users.get.queryKey()`
		queryClient.setQueryData(rspc.users.get.queryKey(), {
			id: 0,
			name: "prefix",
		});
		expect(queryClient.getQueryData(skippedQuery.queryKey)).toBeUndefined();

		// I4: foreign symbol from another ESM/CJS query-core copy is preserved as queryFn
		const foreignSkip: SkipToken = Symbol("skipToken") as any;
		const foreignSkipped = rspc.users.get.queryOptions(foreignSkip);
		expect(foreignSkipped.queryFn).toBe(foreignSkip);

		const skippedInf = rspc.users.list.infiniteQueryOptions({
			input: skipToken,
			initialPageParam: null as string | null,
			getNextPageParam: (p) => p.nextCursor,
		});
		expect(skippedInf.queryFn).toBe(skipToken);

		const sub = rspc.events.ticks.subscribe(foreignSkip, {
			onData: vi.fn(),
		});
		sub.unsubscribe();
		expect(fetchMock).not.toHaveBeenCalled();
	});

	it("paginates infiniteQueryOptions and keeps infinite cache separate from regular queries", async () => {
		const client = createClient<TestProcedures>({
			transport: httpTransport({
				url: "http://test/rspc",
				fetch: async (url) => {
					const input = JSON.parse(
						new URL(url, "http://test").searchParams.get("input")!,
					) as { limit: number; cursor: string | null };
					if (input.cursor === null) {
						return jsonResponse({
							type: "ok",
							data: { items: ["a", "b"], nextCursor: "p2" },
						});
					}
					return jsonResponse({
						type: "ok",
						data: { items: ["c"], nextCursor: null },
					});
				},
			}),
		});

		const rspc = createTanstackQueryUtils(client);
		const queryClient = new QueryClient();

		const infOpts = rspc.users.list.infiniteQueryOptions({
			input: (pageParam: string | null) => ({ limit: 2, cursor: pageParam }),
			initialPageParam: null as string | null,
			getNextPageParam: (last) => last.nextCursor,
		});

		const data = await queryClient.fetchInfiniteQuery({
			...infOpts,
			pages: 2,
		});
		expect(data.pages).toEqual([
			{ items: ["a", "b"], nextCursor: "p2" },
			{ items: ["c"], nextCursor: null },
		]);
		expect(data.pageParams).toEqual([null, "p2"]);
		expect(infOpts.queryKey).toEqual([
			"rspc",
			"users",
			"list",
			{ type: "infinite", input: { limit: 2, cursor: null } },
		]);
	});

	it("executes mutationOptions and propagates typed RspcError", async () => {
		const client = createClient<TestProcedures>({
			transport: httpTransport({
				url: "http://test/rspc",
				fetch: async (_url, init) => {
					const body = JSON.parse(init?.body ?? "null") as { name: string };
					if (!body.name) {
						return jsonResponse(
							{ type: "error", error: { code: "EmptyName" } },
							422,
						);
					}
					return jsonResponse({
						type: "ok",
						data: { id: 9, name: body.name },
					});
				},
			}),
		});

		const rspc = createTanstackQueryUtils(client);
		const queryClient = new QueryClient();
		const observer = new MutationObserver(
			queryClient,
			rspc.users.create.mutationOptions(),
		);

		const created = await observer.mutate({ name: "Ada" });
		expect(created).toEqual({ id: 9, name: "Ada" });

		try {
			await observer.mutate({ name: "" });
			expect.unreachable("should fail");
		} catch (err) {
			expect(isRspcError<AppError>(err) && err.kind === "domain").toBe(true);
		}
	});

	it("isolates keys with custom baseKey and guards against Promise/coercion traps", async () => {
		const client = createClient<TestProcedures>({
			transport: httpTransport({
				url: "http://test/rspc",
				fetch: async () => jsonResponse({ type: "ok", data: "ok" }),
			}),
		});

		const tenantA = createTanstackQueryUtils(client, { baseKey: ["tenant-a"] });
		const tenantB = createTanstackQueryUtils(client, { baseKey: ["tenant-b"] });

		expect(tenantA.pathKey()).toEqual(["tenant-a"]);
		expect(tenantA.users.get.queryKey({ id: 1 })).toEqual([
			"tenant-a",
			"users",
			"get",
			{ type: "query", input: { id: 1 } },
		]);
		expect(tenantB.users.get.queryKey({ id: 1 })).toEqual([
			"tenant-b",
			"users",
			"get",
			{ type: "query", input: { id: 1 } },
		]);

		// Must not hang when returned from an async function
		expect(await Promise.resolve(tenantA)).toBe(tenantA);
		expect(JSON.stringify({ utils: tenantA })).toBe("{}");
	});

	it("streams SSE subscriptions via streamedQueryOptions with default array, custom reducer, refetchMode, skipToken, errors, and cancellation", async () => {
		let abortCount = 0;
		let callIndex = 0;

		const fetchMock: FetchLike = async (url, init) => {
			callIndex++;
			const currentCall = callIndex;
			const input = JSON.parse(
				new URL(url, "http://test").searchParams.get("input")!,
			) as number;

			// Input -1 returns a mid-stream domain error.
			if (input === -1) {
				const body = new ReadableStream({
					start(controller) {
						const enc = new TextEncoder();
						controller.enqueue(enc.encode('data: {"type":"ok","data":10}\n\n'));
						controller.enqueue(
							enc.encode(
								'data: {"type":"error","error":{"code":"EmptyName"}}\n\n',
							),
						);
						controller.close();
					},
				});
				return new Response(body, {
					status: 200,
					headers: { "Content-Type": "text/event-stream" },
				});
			}

			// Input 99 stays open until aborted to test cancellation cleanup.
			if (input === 99) {
				const body = new ReadableStream({
					start(controller) {
						const enc = new TextEncoder();
						controller.enqueue(enc.encode('data: {"type":"ok","data":1}\n\n'));
						init?.signal?.addEventListener("abort", () => {
							abortCount++;
							try {
								controller.close();
							} catch {}
						});
					},
					cancel() {
						abortCount++;
					},
				});
				return new Response(body, {
					status: 200,
					headers: { "Content-Type": "text/event-stream" },
				});
			}

			// Normal finite stream: emits `currentCall * 10 + i` for i in 0..input.
			const body = new ReadableStream({
				start(controller) {
					const enc = new TextEncoder();
					for (let i = 0; i < input; i++) {
						controller.enqueue(
							enc.encode(
								`data: {"type":"ok","data":${currentCall * 10 + i}}\n\n`,
							),
						);
					}
					controller.enqueue(enc.encode('data: {"type":"done"}\n\n'));
					controller.close();
				},
			});
			return new Response(body, {
				status: 200,
				headers: { "Content-Type": "text/event-stream" },
			});
		};

		const client = createClient<TestProcedures>({
			transport: httpTransport({ url: "http://test/rspc", fetch: fetchMock }),
		});
		const rspc = createTanstackQueryUtils(client);
		const queryClient = new QueryClient({
			defaultOptions: { queries: { retry: false } },
		});

		// 1. Default array accumulation + DataTag-typed getQueryData
		const first = await queryClient.fetchQuery(
			rspc.events.ticks.streamedQueryOptions(3),
		);
		expect(first).toEqual([10, 11, 12]);
		const cached = queryClient.getQueryData(
			rspc.events.ticks.streamedQueryKey(3),
		);
		expectTypeOf(cached).toEqualTypeOf<number[] | undefined>();
		expect(cached).toEqual([10, 11, 12]);

		// 2. refetchMode: "append" appends subsequent stream items onto existing cache data
		const appended = await queryClient.fetchQuery(
			rspc.events.ticks.streamedQueryOptions(3, { refetchMode: "append" }),
		);
		expect(appended).toEqual([10, 11, 12, 20, 21, 22]);

		// 3. Custom reducer + initialValue folds streamed items into a scalar
		const sum = await queryClient.fetchQuery(
			rspc.events.ticks.streamedQueryOptions(2, {
				initialValue: 100,
				reducer: (acc: number, chunk: number) => acc + chunk,
			}),
		);
		expectTypeOf(sum).toEqualTypeOf<number>();
		expect(sum).toBe(100 + 30 + 31);

		// 4. skipToken skips fetching completely
		const callsBeforeSkip = callIndex;
		const skippedOpts = rspc.events.ticks.streamedQueryOptions(skipToken);
		expect(skippedOpts.queryFn).toBe(skipToken);
		expect(skippedOpts.queryKey).toEqual([
			"rspc",
			"events",
			"ticks",
			{ type: "streamed", skipped: true },
		]);
		expect(callIndex).toBe(callsBeforeSkip);

		// 5. Mid-stream domain error rejects with typed RspcError
		await expect(
			queryClient.fetchQuery(rspc.events.ticks.streamedQueryOptions(-1)),
		).rejects.toSatisfy(
			(err: unknown) =>
				isRspcError<AppError>(err) &&
				err.kind === "domain" &&
				err.error.code === "EmptyName",
		);

		// 6. Cancelling a streaming query aborts the underlying SSE fetch
		const pending = queryClient.fetchQuery(
			rspc.events.ticks.streamedQueryOptions(99),
		);
		await new Promise((r) => setTimeout(r, 20));
		await queryClient.cancelQueries({
			queryKey: rspc.events.ticks.streamedQueryKey(99),
		});
		await pending.catch(() => {});
		expect(abortCount).toBeGreaterThanOrEqual(1);
	});
});

// Compile-time check only — never executes React hooks outside a component.
function useTypeChecks(
	rspc: ReturnType<typeof createTanstackQueryUtils<TestProcedures>>,
	maybeId: number | undefined,
) {
	// Standard useQuery: data is User | undefined, error is RspcError<AppError> | null
	const q1 = useQuery(rspc.users.get.queryOptions({ id: 1 }));
	expectTypeOf(q1.data).toEqualTypeOf<User | undefined>();
	expectTypeOf(q1.error).toEqualTypeOf<RspcError<AppError> | null>();

	// Defined initialData: data is User (never undefined!)
	const q2 = useQuery(
		rspc.users.get.queryOptions(
			{ id: 1 },
			{ initialData: { id: 1, name: "Fallback" } },
		),
	);
	expectTypeOf(q2.data).toEqualTypeOf<User>();

	// With select: data is string | undefined
	const q3 = useQuery(
		rspc.users.get.queryOptions({ id: 1 }, { select: (user) => user.name }),
	);
	expectTypeOf(q3.data).toEqualTypeOf<string | undefined>();

	// With skipToken: accepted by useQuery
	const q4 = useQuery(
		rspc.users.get.queryOptions(
			maybeId !== undefined ? { id: maybeId } : skipToken,
		),
	);
	expectTypeOf(q4.data).toEqualTypeOf<User | undefined>();

	// Null-input query with 0 args + useSuspenseQuery
	const sq = useSuspenseQuery(rspc.version.queryOptions());
	expectTypeOf(sq.data).toEqualTypeOf<string>();
	expectTypeOf(sq.error).toEqualTypeOf<RspcError<AppError> | null>();

	// I3 & N9: useSuspenseQuery MUST reject skipToken on typed, null, any, and unknown inputs!
	// @ts-expect-error skipToken is disallowed in useSuspenseQuery
	useSuspenseQuery(rspc.users.get.queryOptions(skipToken));
	// @ts-expect-error skipToken is disallowed in useSuspenseQuery
	useSuspenseQuery(rspc.version.queryOptions(skipToken));
	// @ts-expect-error skipToken is disallowed in useSuspenseQuery even for `input: any`
	useSuspenseQuery(rspc.anyInput.queryOptions(skipToken));
	// @ts-expect-error skipToken is disallowed in useSuspenseQuery even for `input: unknown`
	useSuspenseQuery(rspc.unknownInput.queryOptions(skipToken));

	// Infinite query + useSuspenseInfiniteQuery
	const iq = useInfiniteQuery(
		rspc.users.list.infiniteQueryOptions({
			input: (cursor: string | null) => ({ limit: 10, cursor }),
			initialPageParam: null as string | null,
			getNextPageParam: (page) => page.nextCursor,
		}),
	);
	expectTypeOf(iq.data).toEqualTypeOf<
		InfiniteData<PostPage, string | null> | undefined
	>();
	expectTypeOf(iq.error).toEqualTypeOf<RspcError<AppError> | null>();

	const siq = useSuspenseInfiniteQuery(
		rspc.users.list.infiniteQueryOptions({
			input: (cursor: string | null) => ({ limit: 10, cursor }),
			initialPageParam: null as string | null,
			getNextPageParam: (page) => page.nextCursor,
		}),
	);
	expectTypeOf(siq.data).toEqualTypeOf<InfiniteData<PostPage, string | null>>();

	// Mutation with required input, null input (0 args), and nullable `T | null` input (0 args or value — I7!)
	const m1 = useMutation(rspc.users.create.mutationOptions());
	m1.mutate({ name: "Ada" });
	expectTypeOf(m1.data).toEqualTypeOf<User | undefined>();
	expectTypeOf(m1.error).toEqualTypeOf<RspcError<AppError> | null>();

	const m2 = useMutation(rspc.users.reset.mutationOptions());
	m2.mutate();
	expectTypeOf(m2.data).toEqualTypeOf<boolean | undefined>();

	const m3 = useMutation(rspc.users.maybeUpdate.mutationOptions());
	m3.mutate();
	m3.mutate(null);
	m3.mutate({ note: "hi" });

	// Streamed subscription query options: default array, custom reducer, skipToken, Suspense
	const st1 = useQuery(rspc.events.ticks.streamedQueryOptions(5));
	expectTypeOf(st1.data).toEqualTypeOf<number[] | undefined>();
	expectTypeOf(st1.error).toEqualTypeOf<RspcError<AppError> | null>();

	const st2 = useQuery(
		rspc.events.ticks.streamedQueryOptions(5, {
			initialValue: 0,
			reducer: (acc, chunk) => acc + chunk,
		}),
	);
	expectTypeOf(st2.data).toEqualTypeOf<number | undefined>();

	const stSkip = useQuery(
		rspc.events.ticks.streamedQueryOptions(
			maybeId !== undefined ? maybeId : skipToken,
		),
	);
	expectTypeOf(stSkip.data).toEqualTypeOf<number[] | undefined>();

	const stSusp = useSuspenseQuery(rspc.events.ticks.streamedQueryOptions(5));
	expectTypeOf(stSusp.data).toEqualTypeOf<number[]>();

	// @ts-expect-error skipToken is disallowed in useSuspenseQuery for streamed queries
	useSuspenseQuery(rspc.events.ticks.streamedQueryOptions(skipToken));
}

describe("@rspc/tanstack-query type-level compatibility with @tanstack/react-query v5", () => {
	it("infers TData, TError (RspcError<AppError>), initialData, select, Suspense, Infinite, and Mutation types", () => {
		expect(typeof useTypeChecks).toBe("function");
	});
});
