import {
	type ContextHeaderValue,
	contextHeader,
	createClient,
	type FetchLike,
	httpTransport,
	type Invalidation,
	isRspcError,
	type RspcError,
	RspcMiddlewareError,
} from "@rspc/client";
import {
	type InfiniteData,
	MutationObserver,
	QueryClient,
	QueryObserver,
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
import {
	type CreateTanstackQueryUtilsOptions,
	createTanstackQueryUtils,
} from "./index";

type AppError =
	{ code: "NotFound"; detail: { id: number } } | { code: "EmptyName" };

type User = { id: number; name: string };
type PostPage = { items: string[]; nextCursor: string | null };

type Route<Kind, Input, Output> = {
	kind: Kind;
	input: Input;
	output: Output;
	error: AppError;
};

type TestProcedures = {
	version: Route<"query", null, string>;
	anyInput: Route<"query", any, string>;
	unknownInput: Route<"query", unknown, string>;
	users: {
		get: Route<"query", { id: number }, User>;
		list: Route<"query", { limit: number; cursor: string | null }, PostPage>;
		create: Route<"mutation", { name: string }, User>;
		reset: Route<"mutation", null, boolean>;
		maybeUpdate: Route<"mutation", { note: string } | null, boolean>;
	};
	newsletter: {
		subscribe: Route<"mutation", { email: string }, boolean>;
	};
	events: {
		ticks: Route<"subscription", number, number>;
	};
};

function testClient(fetch: FetchLike, url = "http://test/rspc") {
	return createClient<TestProcedures>({
		transport: httpTransport({ url, fetch }),
	});
}

function jsonResponse(body: unknown, status = 200): Response {
	return new Response(JSON.stringify(body), {
		status,
		headers: { "Content-Type": "application/json" },
	});
}

describe("@rspc/tanstack-query runtime behavior", () => {
	it("explains when a wrapper hides the rspc client runtime", () => {
		const wrapped = new Proxy(testClient(vi.fn()), {
			get: (target, key) =>
				typeof key === "symbol" ? undefined : Reflect.get(target, key),
		});
		expect(() => createTanstackQueryUtils(wrapped)).toThrow(
			/createClient.*symbol/,
		);
	});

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

		const client = testClient(fetchMock);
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
		expect(rspc.version.queryKey({ input: null })).toEqual([
			"rspc",
			"version",
			{ type: "query" },
		]);

		const ver = await queryClient.fetchQuery(rspc.version.queryOptions());
		expect(ver).toBe("0.5.0");
		expect(queryClient.getQueryData(rspc.version.queryKey())).toBe("0.5.0");

		const u1 = await queryClient.fetchQuery(
			rspc.users.get.queryOptions({ input: { id: 1 } }),
		);
		const u2 = await queryClient.fetchQuery(
			rspc.users.get.queryOptions({ input: { id: 2 } }),
		);
		expect(u1.name).toBe("user-1-v1");
		expect(u2.name).toBe("user-2-v2");

		// DataTag lets getQueryData/setQueryData infer User directly
		const cached1 = queryClient.getQueryData(
			rspc.users.get.queryKey({ input: { id: 1 } }),
		);
		expectTypeOf(cached1).toEqualTypeOf<User | undefined>();
		expect(cached1).toEqual(u1);

		// Invalidating `users` namespace marks BOTH users.get queries stale, not `version`
		await queryClient.invalidateQueries(rspc.users.pathFilter());
		expect(
			queryClient.getQueryState(rspc.users.get.queryKey({ input: { id: 1 } }))
				?.isInvalidated,
		).toBe(true);
		expect(
			queryClient.getQueryState(rspc.users.get.queryKey({ input: { id: 2 } }))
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
		const client = testClient(async (url) => {
			seenUrls.push(url);
			return jsonResponse({ type: "ok", data: true });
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
		expect(await observer.mutate({ input: { email: "ada@example.com" } })).toBe(
			true,
		);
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

		const client = testClient(async (_url, init) => {
			seenMethod = init?.method;
			seenHeader = init?.headers?.get("x-trace") ?? null;
			return await new Promise<Response>((_resolve, reject) => {
				init?.signal?.addEventListener("abort", () => {
					aborted = true;
					reject(
						init.signal?.reason ?? new DOMException("Aborted", "AbortError"),
					);
				});
			});
		});

		const rspc = createTanstackQueryUtils(client);
		const opts = rspc.version.queryOptions({
			rspc: { method: "POST", headers: { "X-Trace": "abc" } },
			staleTime: 1000,
		});

		// `rspc` option must not leak into TanStack Query options object
		expect("rspc" in opts).toBe(false);
		expect("input" in opts).toBe(false);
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
		const client = testClient(fetchMock);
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

		const skippedInfDirect = rspc.users.list.infiniteQueryOptions(skipToken);
		expect(skippedInfDirect.queryFn).toBe(skipToken);

		const sub = rspc.events.ticks.subscribe(foreignSkip);
		sub.unsubscribe();
		expect(fetchMock).not.toHaveBeenCalled();
	});

	it("paginates infiniteQueryOptions and keeps infinite cache separate from regular queries", async () => {
		const client = testClient(async (url) => {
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
		const client = testClient(async (_url, init) => {
			const body = JSON.parse(init?.body ?? "null").input as { name: string };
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
		});

		const rspc = createTanstackQueryUtils(client);
		const queryClient = new QueryClient();
		const observer = new MutationObserver(
			queryClient,
			rspc.users.create.mutationOptions(),
		);

		const created = await observer.mutate({ input: { name: "Ada" } });
		expect(created).toEqual({ id: 9, name: "Ada" });

		try {
			await observer.mutate({ input: { name: "" } });
			expect.unreachable("should fail");
		} catch (err) {
			expect(isRspcError<AppError>(err) && err.kind === "domain").toBe(true);
		}
	});

	it("isolates keys with custom baseKey and guards against Promise/coercion traps", async () => {
		const client = testClient(async () =>
			jsonResponse({ type: "ok", data: "ok" }),
		);

		const tenantA = createTanstackQueryUtils(client, { baseKey: ["tenant-a"] });
		const tenantB = createTanstackQueryUtils(client, { baseKey: ["tenant-b"] });

		expect(tenantA.pathKey()).toEqual(["tenant-a"]);
		expect(tenantA.users.get.queryKey({ input: { id: 1 } })).toEqual([
			"tenant-a",
			"users",
			"get",
			{ type: "query", input: { id: 1 } },
		]);
		expect(tenantB.users.get.queryKey({ input: { id: 1 } })).toEqual([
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

		const client = testClient(fetchMock);
		const rspc = createTanstackQueryUtils(client);
		const queryClient = new QueryClient({
			defaultOptions: { queries: { retry: false } },
		});

		// 1. Default array accumulation + DataTag-typed getQueryData
		const first = await queryClient.fetchQuery(
			rspc.events.ticks.streamedQueryOptions({ input: 3 }),
		);
		expect(first).toEqual([10, 11, 12]);
		const cached = queryClient.getQueryData(
			rspc.events.ticks.streamedQueryKey({ input: 3 }),
		);
		expectTypeOf(cached).toEqualTypeOf<number[] | undefined>();
		expect(cached).toEqual([10, 11, 12]);

		// 2. refetchMode: "append" appends subsequent stream items onto existing cache data
		const appended = await queryClient.fetchQuery(
			rspc.events.ticks.streamedQueryOptions({
				input: 3,
				refetchMode: "append",
			}),
		);
		expect(appended).toEqual([10, 11, 12, 20, 21, 22]);

		// 3. Custom reducer + initialValue folds streamed items into a scalar
		const sum = await queryClient.fetchQuery(
			rspc.events.ticks.streamedQueryOptions({
				input: 2,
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
			queryClient.fetchQuery(
				rspc.events.ticks.streamedQueryOptions({ input: -1 }),
			),
		).rejects.toSatisfy(
			(err: unknown) =>
				isRspcError<AppError>(err) &&
				err.kind === "domain" &&
				err.error.code === "EmptyName",
		);

		// 6. Cancelling a streaming query aborts the underlying SSE fetch
		const pending = queryClient.fetchQuery(
			rspc.events.ticks.streamedQueryOptions({ input: 99 }),
		);
		await new Promise((r) => setTimeout(r, 20));
		await queryClient.cancelQueries({
			queryKey: rspc.events.ticks.streamedQueryKey({ input: 99 }),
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
	const q1 = useQuery(rspc.users.get.queryOptions({ input: { id: 1 } }));
	expectTypeOf(q1.data).toEqualTypeOf<User | undefined>();
	expectTypeOf(q1.error).toEqualTypeOf<RspcError<AppError> | null>();

	// Defined initialData: data is User (never undefined!)
	const q2 = useQuery(
		rspc.users.get.queryOptions({
			input: { id: 1 },
			initialData: { id: 1, name: "Fallback" },
		}),
	);
	expectTypeOf(q2.data).toEqualTypeOf<User>();

	// With select: data is string | undefined
	const q3 = useQuery(
		rspc.users.get.queryOptions({
			input: { id: 1 },
			select: (user) => user.name,
		}),
	);
	expectTypeOf(q3.data).toEqualTypeOf<string | undefined>();

	// With opts | skipToken: accepted by useQuery and preserves `select` inference
	const q4 = useQuery(
		rspc.users.get.queryOptions(
			maybeId !== undefined
				? { input: { id: maybeId }, select: (user) => user.name }
				: skipToken,
		),
	);
	expectTypeOf(q4.data).toEqualTypeOf<string | undefined>();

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

	// Mutation with uniform `{ input }` variables (and 0-arg `mutate()` for unit/nullable inputs)
	const m1 = useMutation(rspc.users.create.mutationOptions());
	m1.mutate({ input: { name: "Ada" } });
	expectTypeOf(m1.data).toEqualTypeOf<User | undefined>();
	expectTypeOf(m1.error).toEqualTypeOf<RspcError<AppError> | null>();

	const m2 = useMutation(rspc.users.reset.mutationOptions());
	m2.mutate();
	m2.mutate({ input: null });
	expectTypeOf(m2.data).toEqualTypeOf<boolean | undefined>();

	const m3 = useMutation(rspc.users.maybeUpdate.mutationOptions());
	m3.mutate();
	m3.mutate({ input: null });
	m3.mutate({ input: { note: "hi" } });

	// Streamed subscription query options: default array, custom reducer, skipToken, Suspense
	const st1 = useQuery(rspc.events.ticks.streamedQueryOptions({ input: 5 }));
	expectTypeOf(st1.data).toEqualTypeOf<number[] | undefined>();
	expectTypeOf(st1.error).toEqualTypeOf<RspcError<AppError> | null>();

	const st2 = useQuery(
		rspc.events.ticks.streamedQueryOptions({
			input: 5,
			initialValue: 0,
			reducer: (acc, chunk) => acc + chunk,
		}),
	);
	expectTypeOf(st2.data).toEqualTypeOf<number | undefined>();

	const stSkip = useQuery(
		rspc.events.ticks.streamedQueryOptions(
			maybeId !== undefined ? { input: maybeId } : skipToken,
		),
	);
	expectTypeOf(stSkip.data).toEqualTypeOf<number[] | undefined>();

	const stSusp = useSuspenseQuery(
		rspc.events.ticks.streamedQueryOptions({ input: 5 }),
	);
	expectTypeOf(stSusp.data).toEqualTypeOf<number[]>();

	// @ts-expect-error skipToken is disallowed in useSuspenseQuery for streamed queries
	useSuspenseQuery(rspc.events.ticks.streamedQueryOptions(skipToken));
}

describe("@rspc/tanstack-query type-level compatibility with @tanstack/react-query v5", () => {
	it("infers TData, TError (RspcError<AppError>), initialData, select, Suspense, Infinite, and Mutation types", () => {
		expect(typeof useTypeChecks).toBe("function");
	});
});

type AuthMwError = { code: "Expired" } | { code: "Forbidden" };

type AuthProcedure<Kind, Input = null, Output = string> = {
	kind: Kind;
	input: Input;
	output: Output;
	error: AppError;
	context: { auth: ContextHeaderValue<"auth"> };
	middlewareError: AuthMwError;
};

type ContextTestProcedures = {
	publicInfo: Route<"query", null, string>;
	publicEchoEnvelope: Route<
		"mutation",
		{ input: string; context: { auth: null } },
		{ input: string; context: { auth: null } }
	>;
	ctx: {
		profile: {
			kind: "query";
			input: null;
			output: string;
			error: AppError;
			context: {
				auth: ContextHeaderValue<"auth">;
				tenant: ContextHeaderValue<"tenant"> | null;
			};
			middlewareError: AuthMwError;
		};
		feed: AuthProcedure<"query", { cursor: string | null }, PostPage>;
		update: AuthProcedure<"mutation", { name: string }>;
		ping: AuthProcedure<"mutation">;
		stream: AuthProcedure<"subscription">;
	};
};

const testContextHeaders = {
	auth: "authorization",
	tenant: "x-tenant-id",
} as const;

describe("@rspc/tanstack-query ContextHeader & RspcMiddlewareError", () => {
	it("keys caches by identity id (never tokens), rotates value() on refetch, supports skipToken, and unpacks mutation variables", async () => {
		let tokenSeq = 0;
		const seenAuthHeaders: (string | null)[] = [];
		const valueSpy = vi.fn(async () => {
			tokenSeq += 1;
			return `Bearer token-${tokenSeq}`;
		});

		const mockFetch: FetchLike = async (input, init) => {
			const url = String(input);
			const headers = new Headers(init?.headers);
			const auth = headers.get("authorization");
			const tenant = headers.get("x-tenant-id");
			seenAuthHeaders.push(auth);

			if (url.includes("/ctx.profile")) {
				if (auth === "Bearer forbidden") {
					return jsonResponse(
						{ type: "middleware_error", error: { code: "Forbidden" } },
						403,
					);
				}
				return jsonResponse({
					type: "ok",
					data: `${auth}:${tenant ?? "none"}`,
				});
			}
			if (url.includes("/ctx.update")) {
				const body = JSON.parse(String(init?.body)).input as { name: string };
				return jsonResponse({
					type: "ok",
					data: `${auth}:${body.name}`,
				});
			}
			if (url.includes("/ctx.ping")) {
				return jsonResponse({
					type: "ok",
					data: `pong:${auth}`,
				});
			}
			if (url.includes("/publicEchoEnvelope")) {
				return jsonResponse({
					type: "ok",
					data: JSON.parse(String(init?.body)).input,
				});
			}
			return jsonResponse({ type: "ok", data: "public" });
		};

		const client = createClient<ContextTestProcedures>({
			contextHeaders: testContextHeaders,
			transport: httpTransport({ url: "/rspc", fetch: mockFetch }),
		});
		const rspc = createTanstackQueryUtils(client);
		const queryClient = new QueryClient();

		const aliceAuth = contextHeader("auth", {
			id: "user_alice",
			value: valueSpy,
		});
		const bobAuth = contextHeader("auth", {
			id: "user_bob",
			value: async () => "Bearer bob-tok",
		});
		const org1 = contextHeader("tenant", "org_1");

		const aliceOpts = { context: { auth: aliceAuth, tenant: org1 } };
		const bobOpts = { context: { auth: bobAuth, tenant: null } };

		// Key construction MUST embed stable ids and MUST NOT call value()!
		const aliceKey = rspc.ctx.profile.queryKey(aliceOpts);
		expect(aliceKey).toEqual([
			"rspc",
			"ctx",
			"profile",
			{ type: "query", context: { auth: "user_alice", tenant: "org_1" } },
		]);
		expect(valueSpy).not.toHaveBeenCalled();

		// Cache isolation across identities: Alice and Bob cache separately in one QueryClient!
		const alice1 = await queryClient.fetchQuery(
			rspc.ctx.profile.queryOptions(aliceOpts),
		);
		const bob1 = await queryClient.fetchQuery(
			rspc.ctx.profile.queryOptions(bobOpts),
		);
		expect(alice1).toBe("Bearer token-1:org_1");
		expect(bob1).toBe("Bearer bob-tok:none");
		expect(queryClient.getQueryData(rspc.ctx.profile.queryKey(aliceOpts))).toBe(
			"Bearer token-1:org_1",
		);
		expect(queryClient.getQueryData(rspc.ctx.profile.queryKey(bobOpts))).toBe(
			"Bearer bob-tok:none",
		);

		// Invalidating via pathFilter invalidates across ALL identities and calls fresh value()!
		await queryClient.invalidateQueries(rspc.ctx.pathFilter());
		const alice2 = await queryClient.fetchQuery(
			rspc.ctx.profile.queryOptions(aliceOpts),
		);
		expect(alice2).toBe("Bearer token-2:org_1");
		expect(valueSpy).toHaveBeenCalledTimes(2);

		// Native queryOptions(skipToken) skips fetch without requiring context!
		const skipped = rspc.ctx.profile.queryOptions(skipToken);
		expect(skipped.queryFn).toBe(skipToken);
		expect(skipped.queryKey).toEqual([
			"rspc",
			"ctx",
			"profile",
			{ type: "query", skipped: true },
		]);

		// streamedQueryKey & streamedQueryOptions embed context ids without calling value()
		const streamKey = rspc.ctx.stream.streamedQueryKey({
			context: { auth: aliceAuth },
		});
		expect(streamKey).toEqual([
			"rspc",
			"ctx",
			"stream",
			{ type: "streamed", context: { auth: "user_alice" } },
		]);
		expect(valueSpy).toHaveBeenCalledTimes(2);

		const skippedStream = rspc.ctx.stream.streamedQueryOptions(skipToken);
		expect(skippedStream.queryFn).toBe(skipToken);
		expect(skippedStream.queryKey).toEqual([
			"rspc",
			"ctx",
			"stream",
			{ type: "streamed", skipped: true },
		]);

		// Middleware error surfaces as RspcMiddlewareError
		const forbiddenAuth = contextHeader("auth", {
			id: "user_forbidden",
			value: async () => "Bearer forbidden",
		});
		try {
			await queryClient.fetchQuery(
				rspc.ctx.profile.queryOptions({
					context: { auth: forbiddenAuth, tenant: null },
				}),
			);
			expect.unreachable("should reject with middleware error");
		} catch (err) {
			expect(err).toBeInstanceOf(RspcMiddlewareError);
			if (
				isRspcError<AppError, AuthMwError>(err) &&
				err.kind === "middleware"
			) {
				expect(err.status).toBe(403);
				expect(err.error).toEqual({ code: "Forbidden" });
			}
		}

		// Mutation with { input, context } and unit-input { context } shorthand
		const updateMut = new MutationObserver(
			queryClient,
			rspc.ctx.update.mutationOptions(),
		);
		expect(
			await updateMut.mutate({
				input: { name: "Grace" },
				context: { auth: bobAuth },
			}),
		).toBe("Bearer bob-tok:Grace");

		const pingMut = new MutationObserver(
			queryClient,
			rspc.ctx.ping.mutationOptions(),
		);
		expect(await pingMut.mutate({ context: { auth: bobAuth } })).toBe(
			"pong:Bearer bob-tok",
		);

		// Context-free mutation whose input happens to have `{ input, context: { auth: null } }`
		// is passed through untouched with zero shape guessing!
		const echoMut = new MutationObserver(
			queryClient,
			rspc.publicEchoEnvelope.mutationOptions(),
		);
		const trickyPayload = { input: "hello", context: { auth: null } } as const;
		expect(await echoMut.mutate({ input: trickyPayload })).toEqual(
			trickyPayload,
		);
	});

	it("enforces compile-time ContextHeader + RspcMiddlewareError types with @tanstack/react-query v5", () => {
		expect(typeof useCtxTypeChecks).toBe("function");
	});
});

// Compile-time check only — never executes React hooks outside a component.
function useCtxTypeChecks(
	rspc: ReturnType<typeof createTanstackQueryUtils<ContextTestProcedures>>,
	auth: ContextHeaderValue<"auth">,
	maybeAuth: ContextHeaderValue<"auth"> | undefined,
) {
	// Active context -> RspcError<AppError, AuthMwError> | null, compatible with useSuspenseQuery
	const q = useQuery(
		rspc.ctx.profile.queryOptions({
			context: { auth, tenant: null },
		}),
	);
	expectTypeOf(q.data).toEqualTypeOf<string | undefined>();
	expectTypeOf(q.error).toEqualTypeOf<RspcError<
		AppError,
		AuthMwError
	> | null>();

	const sq = useSuspenseQuery(
		rspc.ctx.profile.queryOptions({
			context: { auth, tenant: null },
		}),
	);
	expectTypeOf(sq.data).toEqualTypeOf<string>();

	// Single-expression opts | skipToken works in useQuery and preserves `select` inference
	const skippedQ = useQuery(
		rspc.ctx.profile.queryOptions(
			maybeAuth
				? {
						context: { auth: maybeAuth, tenant: null },
						select: (s) => s.length,
						staleTime: 60_000,
					}
				: skipToken,
		),
	);
	expectTypeOf(skippedQ.data).toEqualTypeOf<number | undefined>();
	expectTypeOf(skippedQ.error).toEqualTypeOf<RspcError<
		AppError,
		AuthMwError
	> | null>();

	useSuspenseQuery(
		// @ts-expect-error useSuspenseQuery rejects skipToken
		rspc.ctx.profile.queryOptions(skipToken),
	);

	useSuspenseQuery(
		// @ts-expect-error useSuspenseQuery rejects conditional opts | skipToken
		rspc.ctx.profile.queryOptions(
			maybeAuth ? { context: { auth: maybeAuth, tenant: null } } : skipToken,
		),
	);

	// @ts-expect-error context does not accept skipToken — use queryOptions(auth ? { context } : skipToken)
	rspc.ctx.profile.queryOptions({ context: skipToken });

	// @ts-expect-error missing context on context-requiring queryOptions
	rspc.ctx.profile.queryOptions({});

	// Infinite query: supports opts | skipToken; context rejects skipToken
	const skippedInf = useInfiniteQuery(
		rspc.ctx.feed.infiniteQueryOptions(
			maybeAuth
				? {
						input: (cursor: string | null) => ({ cursor }),
						context: { auth: maybeAuth },
						initialPageParam: null as string | null,
						getNextPageParam: (p) => p.nextCursor,
					}
				: skipToken,
		),
	);
	expectTypeOf(skippedInf.data).toEqualTypeOf<
		InfiniteData<PostPage, string | null> | undefined
	>();
	rspc.ctx.feed.infiniteQueryOptions(skipToken);
	rspc.ctx.feed.infiniteQueryOptions({
		input: (cursor: string | null) => ({ cursor }),
		initialPageParam: null as string | null,
		getNextPageParam: () => undefined,
		// @ts-expect-error context does not accept skipToken on infiniteQueryOptions
		context: skipToken,
	});

	// @ts-expect-error context is disallowed on mutationOptions (pass at mutate time instead)
	rspc.ctx.update.mutationOptions({ context: { auth } });

	// @ts-expect-error context is disallowed on procedure without context header
	rspc.publicInfo.queryOptions({ context: { auth } });

	// Mutations require { input, context } (and optional input for unit procedures)
	const mUpdate = useMutation(rspc.ctx.update.mutationOptions());
	mUpdate.mutate({ input: { name: "Ada" }, context: { auth } });
	expectTypeOf(mUpdate.error).toEqualTypeOf<RspcError<
		AppError,
		AuthMwError
	> | null>();

	const mPing = useMutation(rspc.ctx.ping.mutationOptions());
	mPing.mutate({ context: { auth } });

	// Streamed query options with ContextHeader thread RspcError<AppError, AuthMwError> and require context
	const sqStream = useQuery(
		rspc.ctx.stream.streamedQueryOptions({ context: { auth } }),
	);
	expectTypeOf(sqStream.data).toEqualTypeOf<string[] | undefined>();
	expectTypeOf(sqStream.error).toEqualTypeOf<RspcError<
		AppError,
		AuthMwError
	> | null>();

	const sqStreamSkipped = useQuery(
		rspc.ctx.stream.streamedQueryOptions(
			maybeAuth ? { context: { auth: maybeAuth } } : skipToken,
		),
	);
	expectTypeOf(sqStreamSkipped.data).toEqualTypeOf<string[] | undefined>();

	useSuspenseQuery(
		// @ts-expect-error useSuspenseQuery rejects skipToken for streamedQueryOptions
		rspc.ctx.stream.streamedQueryOptions(skipToken),
	);

	// @ts-expect-error context does not accept skipToken on streamedQueryOptions
	rspc.ctx.stream.streamedQueryOptions({ context: skipToken });

	// @ts-expect-error missing context on context-requiring streamedQueryOptions
	rspc.ctx.stream.streamedQueryOptions({});

	// subscribe accepts opts | skipToken, but rejects context: skipToken
	rspc.ctx.stream.subscribe(skipToken);
	rspc.ctx.stream.subscribe(
		maybeAuth ? { context: { auth: maybeAuth }, onData: () => {} } : skipToken,
	);
	// @ts-expect-error context does not accept skipToken on subscribe
	rspc.ctx.stream.subscribe({ context: skipToken });
}

describe("server-directed invalidation", () => {
	function reply(data: unknown, invalidations: Invalidation[]): FetchLike {
		return async () => jsonResponse({ type: "ok", data, invalidations });
	}

	async function checkInvalidation(
		cache: QueryClient,
		stale: (readonly unknown[])[],
		fresh: (readonly unknown[])[],
		mutate: () => Promise<unknown>,
	) {
		for (const key of [...stale, ...fresh]) cache.setQueryData(key, "seed");
		await mutate();
		for (const key of stale)
			expect(cache.getQueryState(key)?.isInvalidated).toBe(true);
		for (const key of fresh)
			expect(cache.getQueryState(key)?.isInvalidated).toBe(false);
	}

	it("distinguishes unit, exact and whole-query inputs, base keys and stream kinds", async () => {
		const client = testClient(
			reply(true, [
				{ path: ["anyInput"], input: null },
				{ path: ["users", "get"], input: { id: 1 } },
				{ path: ["users", "list"] },
				{ path: ["events", "ticks"] },
			]),
			"/rspc",
		);
		const cache = new QueryClient();
		const rspc = createTanstackQueryUtils(client, { baseKey: ["test", 1] });
		const list = { limit: 1, cursor: null };
		const stale = [
			rspc.anyInput.queryKey(),
			rspc.users.get.queryKey({ input: { id: 1 } }),
			rspc.users.list.queryKey({ input: list }),
			rspc.users.list.infiniteQueryKey({ input: list }),
		];
		const fresh = [
			rspc.anyInput.queryKey({ input: 0 }),
			rspc.anyInput.queryKey({ input: false }),
			rspc.users.get.queryKey({ input: { id: 1, page: 2 } as { id: number } }),
			rspc.events.ticks.streamedQueryKey({ input: 1 }),
			rspc.users.list.queryOptions(skipToken).queryKey,
			createTanstackQueryUtils(client).users.list.queryKey({ input: list }),
			["test", 1, "users", "list", "descendant", { type: "query" }],
		];
		await checkInvalidation(cache, stale, fresh, () =>
			new MutationObserver(cache, rspc.users.reset.mutationOptions()).mutate(
				undefined,
			),
		);
	});

	it("matches public and same-user queries and skips missing or different identities", async () => {
		const client = createClient<ContextTestProcedures>({
			contextHeaders: testContextHeaders,
			transport: httpTransport({
				url: "/rspc",
				fetch: reply("saved", [
					{ path: ["publicInfo"] },
					{ path: ["ctx", "feed"] },
					{ path: ["ctx", "profile"] },
				]),
			}),
		});
		const cache = new QueryClient();
		const rspc = createTanstackQueryUtils(client);
		const auth = contextHeader("auth", "alice");
		const feed = (user: typeof auth) =>
			rspc.ctx.feed.queryKey({
				input: { cursor: null },
				context: { auth: user },
			});
		const stale = [rspc.publicInfo.queryKey(), feed(auth)];
		const fresh = [
			feed(contextHeader("auth", "bob")),
			rspc.ctx.profile.queryKey({ context: { auth, tenant: null } }),
			rspc.ctx.profile.queryKey({
				context: { auth, tenant: contextHeader("tenant", "org_1") },
			}),
		];
		await checkInvalidation(cache, stale, fresh, () =>
			new MutationObserver(cache, rspc.ctx.ping.mutationOptions()).mutate({
				context: { auth },
			}),
		);
	});

	it("replaces an in-flight initial read before onSuccess", async () => {
		const first = Promise.withResolvers<Response>();
		const started = Promise.withResolvers<void>();
		let reads = 0;
		const client = testClient(async (url) => {
			if (url.endsWith("/users.reset"))
				return jsonResponse({
					type: "ok",
					data: true,
					invalidations: [{ path: ["version"] }],
				});
			if (++reads === 1) {
				started.resolve();
				return first.promise;
			}
			return jsonResponse({ type: "ok", data: "new" });
		}, "/rspc");
		const cache = new QueryClient();
		const rspc = createTanstackQueryUtils(client);
		const opts = rspc.version.queryOptions();
		const unsubscribe = new QueryObserver(cache, opts).subscribe(() => {});
		try {
			await started.promise;
			const mutation = new MutationObserver(
				cache,
				rspc.users.reset.mutationOptions({
					onSuccess: () => {
						expect(cache.getQueryData(opts.queryKey)).toBe("new");
					},
				}),
			);
			await mutation.mutate(undefined);
			expect(reads).toBe(2);
		} finally {
			first.resolve(jsonResponse({ type: "ok", data: "old" }));
			unsubscribe();
			cache.clear();
		}
	});
});

function freshCache() {
	return new QueryClient({
		defaultOptions: { queries: { staleTime: Infinity } },
	});
}

describe("single-flight cache reconciliation", () => {
	const singleFlight = {
		queries: [["version"]],
		mutations: [["users", "reset"]],
		nonInvalidatingMutations: [["newsletter", "subscribe"]],
	};
	const reply = (value: string) =>
		jsonResponse({
			type: "ok",
			data: true,
			invalidations: [{ path: ["version"] }],
			refreshed: [{ index: 0, data: value }],
		});

	function setup(
		options: CreateTanstackQueryUtilsOptions = { singleFlight: true },
		metadata = true,
	) {
		const writes: {
			body: { refresh?: unknown[] };
			finish: (value: Response) => void;
		}[] = [];
		let reads = 0;
		const client = createClient<TestProcedures>({
			...(metadata ? { singleFlight } : {}),
			transport: httpTransport({
				url: "/rpc",
				fetch: async (_, init) => {
					if (init?.method === "GET")
						return jsonResponse({ type: "ok", data: `refetch-${++reads}` });
					return new Promise<Response>((finish) =>
						writes.push({ body: JSON.parse(String(init?.body)), finish }),
					);
				},
			}),
		});
		const api = createTanstackQueryUtils(client, options);
		const cache = freshCache();
		const query = api.version.queryOptions();
		const key = query.queryKey;
		cache.setQueryData(key, "initial");
		const stop = new QueryObserver(cache, query).subscribe(() => {});
		const write = (disabled = false) =>
			new MutationObserver(
				cache,
				createTanstackQueryUtils(client, options).users.reset.mutationOptions(
					disabled ? { singleFlight: false } : {},
				),
			).mutate();
		const subscribe = () =>
			new MutationObserver(
				cache,
				api.newsletter.subscribe.mutationOptions(),
			).mutate({ input: { email: "user@example.org" } });
		return { client, writes, cache, key, stop, write, subscribe };
	}

	it("requires both manifest and adapter consent and keeps ordinary refetches", async () => {
		for (const [metadata, policy, inline] of [
			[true, undefined, false],
			[true, false, false],
			[true, { maxReads: 0 }, false],
			[true, { maxCandidates: 0 }, false],
			[true, { timeoutMs: 0 }, false],
			[false, true, false],
			[true, { maxReads: 1 }, true],
		] as const) {
			const { writes, cache, key, stop, write } = setup(
				{ singleFlight: policy },
				metadata,
			);
			try {
				const pending = write();
				await vi.waitFor(() => expect(writes).toHaveLength(1), { interval: 1 });
				expect(writes[0]!.body).toEqual(
					inline
						? {
								input: null,
								refresh: [{ path: ["version"], input: null }],
								maxReads: 1,
							}
						: { input: null },
				);
				writes[0]!.finish(reply("inline"));
				await pending;
				expect(writes).toHaveLength(1);
				expect(cache.getQueryData(key)).toBe(inline ? "inline" : "refetch-1");
			} finally {
				stop();
				cache.clear();
			}
		}
	});

	it("keeps automatic reads during confirmed non-invalidating writes in either order", async () => {
		for (const first of [true, false]) {
			const { writes, cache, key, stop, write, subscribe } = setup();
			try {
				const one = first ? subscribe() : write();
				await vi.waitFor(() => expect(writes).toHaveLength(1));
				const two = first ? write() : subscribe();
				await vi.waitFor(() => expect(writes).toHaveLength(2));
				const save = writes[first ? 1 : 0]!;
				const other = writes[first ? 0 : 1]!;
				expect(other.body.refresh).toBeUndefined();
				expect(save.body.refresh).toEqual([{ path: ["version"], input: null }]);
				other.finish(jsonResponse({ type: "ok", data: true }));
				save.finish(reply("inline"));
				await Promise.all([one, two]);
				expect(cache.getQueryData(key)).toBe("inline");
			} finally {
				stop();
				cache.clear();
			}
		}
	});

	it("honors unexpected hints even if bindings classified a mutation as non-invalidating", async () => {
		const { writes, cache, key, stop, subscribe } = setup();
		try {
			const other = subscribe();
			await vi.waitFor(() => expect(writes).toHaveLength(1));
			writes[0]!.finish(reply("unrequested"));
			await other;
			expect(cache.getQueryData(key)).toBe("refetch-1");
		} finally {
			stop();
			cache.clear();
		}
	});

	it("limits offered inputs separately from matches and permits empty call options", async () => {
		const bodies: unknown[] = [];
		const client = createClient<TestProcedures>({
			singleFlight: {
				queries: [["users", "get"]],
				mutations: [["users", "reset"]],
			},
			transport: httpTransport({
				url: "/rpc",
				fetch: async (_, init) => {
					bodies.push(JSON.parse(String(init?.body)));
					return jsonResponse({ type: "ok", data: true });
				},
			}),
		});
		const api = createTanstackQueryUtils(client, {
			singleFlight: { maxCandidates: 2, maxReads: 1, timeoutMs: 40 },
		});
		const cache = freshCache();
		const stops = [1, 2, 3].map((id) => {
			const q = api.users.get.queryOptions({
				input: { id },
				rspc: id === 2 ? {} : { headers: {} },
			});
			cache.setQueryData(
				q.queryKey,
				{ id, name: "Ada" },
				{ updatedAt: 100 + id },
			);
			return new QueryObserver(cache, q).subscribe(() => {});
		});
		try {
			for (const rspc of [
				{},
				{ headers: new Headers() },
				{ headers: { "x-role": "other" } },
			]) {
				await new MutationObserver(
					cache,
					api.users.reset.mutationOptions({ rspc }),
				).mutate();
			}
			const post = {
				input: null,
				maxReads: 1,
				timeoutMs: 40,
				refresh: [3, 2].map((id) => ({
					path: ["users", "get"],
					input: { id },
				})),
			};
			expect(bodies).toEqual([post, post, { input: null }]);
		} finally {
			for (const stop of stops) stop();
			cache.clear();
		}
	});

	it("discards both responses when writes overlap across adapters, including ordinary writes", async () => {
		for (const order of [
			[0, 1],
			[1, 0],
		] as const) {
			const { writes, cache, key, stop, write } = setup();
			const pending = [write(), write(true)];
			await vi.waitFor(() => expect(writes).toHaveLength(2));
			expect(writes[0]?.body.refresh).toEqual([
				{ path: ["version"], input: null },
			]);
			expect(writes[1]?.body.refresh).toBeUndefined();
			for (const i of order) {
				writes[i]?.finish(reply("obsolete"));
				await pending[i];
			}
			expect(cache.getQueryData(key)).toBe("refetch-2");
			stop();
			cache.clear();
		}
	});

	it("keeps late reads, subscriptions and root filters in the original scope", async () => {
		let finish!: (value: Response) => void;
		const client = testClient(
			() =>
				new Promise((resolve) => {
					finish = resolve;
				}),
		);
		const a = createTanstackQueryUtils(client, { scope: "a" });
		const b = createTanstackQueryUtils(client, { scope: null });
		const cache = freshCache();
		const pending = cache.fetchQuery(a.version.queryOptions());
		await vi.waitFor(() => expect(finish).toBeDefined());
		cache.setQueryData(b.version.queryKey(), "anonymous");
		finish(jsonResponse({ type: "ok", data: "private" }));
		await pending;
		await cache.invalidateQueries(a.pathFilter());
		expect(cache.getQueryData(b.version.queryKey())).toBe("anonymous");
		expect(cache.getQueryState(b.version.queryKey())?.isInvalidated).toBe(
			false,
		);
		expect(a.events.ticks.subscriptionKey({ input: 1 })).not.toEqual(
			b.events.ticks.subscriptionKey({ input: 1 }),
		);
		expect(a.users.reset.mutationKey()).not.toEqual(
			b.users.reset.mutationKey(),
		);
		cache.clear();
	});

	it("does not recreate a removed session after a late mutation", async () => {
		const { client, cache, key, stop, write, writes } = setup({
			scope: "a-1",
			singleFlight: true,
		});
		const old = createTanstackQueryUtils(client, { scope: "a-1" });
		const next = createTanstackQueryUtils(client, { scope: "a-2" });
		const pending = write();
		await vi.waitFor(() => expect(writes).toHaveLength(1));
		stop();
		await cache.cancelQueries(old.pathFilter());
		cache.removeQueries(old.pathFilter());
		cache.setQueryData(next.version.queryKey(), "new");
		const state = cache.getQueryState(next.version.queryKey());
		writes[0].finish(reply("old"));
		await pending;
		expect(cache.getQueryState(key)).toBeUndefined();
		expect(cache.getQueryState(next.version.queryKey())).toBe(state);
		cache.clear();
	});

	it("isolates offers, late inline results and ordinary hints on the same client", async () => {
		for (const disabled of [true, false]) {
			const { client, cache, writes, write, stop, key } = setup({
				scope: "a",
				singleFlight: true,
			});
			const b = createTanstackQueryUtils(client, {
				scope: "b",
				singleFlight: true,
			});
			const other = b.version.queryOptions();
			cache.setQueryData(other.queryKey, "other");
			const stopOther = new QueryObserver(cache, other).subscribe(() => {});
			const pending = write(disabled);
			await vi.waitFor(() => expect(writes).toHaveLength(1));
			expect(writes[0].body.refresh).toEqual(
				disabled ? undefined : [{ path: ["version"], input: null }],
			);
			writes[0].finish(reply("updated"));
			await pending;
			expect(cache.getQueryData(key)).toBe(disabled ? "refetch-1" : "updated");
			expect(cache.getQueryData(other.queryKey)).toBe("other");
			expect(cache.getQueryState(other.queryKey)?.isInvalidated).toBe(false);
			stop();
			stopOther();
			cache.clear();
		}
	});

	it("never overwrites an intervening edit or resurrects an evicted query", async () => {
		for (const remove of [false, true]) {
			const { writes, cache, key, stop, write } = setup();
			const pending = write();
			await vi.waitFor(() => expect(writes).toHaveLength(1));
			const seen: unknown[] = [];
			const unsubscribe = cache
				.getQueryCache()
				.subscribe((event) => seen.push(event.query.state.data));
			if (remove) cache.removeQueries({ queryKey: key });
			else cache.setQueryData(key, "optimistic");
			writes[0]?.finish(reply("obsolete"));
			await expect(pending).resolves.toBe(true);
			expect(seen).not.toContain("obsolete");
			expect(cache.getQueryData(key)).toBe(remove ? undefined : "refetch-1");
			unsubscribe();
			stop();
			cache.clear();
		}
	});

	it("uses provider identity, query ownership and opt-outs when offering reads", async () => {
		const offers: unknown[] = [];
		const transport = httpTransport({
			url: "/rpc",
			fetch: async (_, init) => {
				if (init?.method === "POST")
					offers.push(JSON.parse(String(init.body)).refresh);
				return jsonResponse({ type: "ok", data: "ok" });
			},
		});
		const make = () =>
			createClient<ContextTestProcedures>({
				transport,
				contextHeaders: testContextHeaders,
				singleFlight: {
					queries: [
						["ctx", "feed"],
						["ctx", "profile"],
					],
					mutations: [["ctx", "ping"]],
				},
			});
		const client = make();
		const api = createTanstackQueryUtils(client, { singleFlight: true });
		const cache = freshCache();
		const makeAuth = () =>
			contextHeader("auth", { id: "same", value: () => "token" });
		const auth = makeAuth();
		const feed = { input: { cursor: null }, context: { auth } };
		const mount = async (
			options: ReturnType<typeof api.ctx.feed.queryOptions>,
		) => {
			const stop = new QueryObserver(cache, options).subscribe(() => {});
			await cache.fetchQuery(options);
			return stop;
		};
		const ping = (provider = auth, disabled = false) =>
			new MutationObserver(
				cache,
				createTanstackQueryUtils(client, {
					singleFlight: !disabled,
				}).ctx.ping.mutationOptions(),
			).mutate({ context: { auth: provider } });
		const stop = await mount(api.ctx.feed.queryOptions(feed));
		await ping();
		await ping(makeAuth());
		await ping(auth, true);
		stop();
		for (const options of [
			api.ctx.feed.queryOptions({ ...feed, singleFlight: false }),
			api.ctx.feed.queryOptions({
				...feed,
				rspc: { headers: { "x-role": "other" } },
			}),
			createTanstackQueryUtils(make(), {
				singleFlight: true,
			}).ctx.feed.queryOptions(feed),
		]) {
			const unmount = await mount(options);
			await ping();
			unmount();
		}
		expect(offers).toEqual([
			[{ path: ["ctx", "feed"], input: { cursor: null } }],
			undefined,
			undefined,
			undefined,
			undefined,
			undefined,
		]);
		cache.clear();
	});

	it("recovers from cache failures without rejecting or retrying the mutation", async () => {
		const { writes, cache, key, stop, write } = setup();
		cache.setMutationDefaults([], { retry: 1, retryDelay: 0 });
		const report = vi.fn(() => {
			throw Error("reporting failed");
		});
		vi.stubGlobal("reportError", report);
		try {
			const query = cache.getQueryCache().find({ queryKey: key });
			if (!query) throw Error("missing query");
			vi.spyOn(query, "setData").mockImplementationOnce(() => {
				throw Error("cache error");
			});
			const pending = write();
			await vi.waitFor(() => expect(writes).toHaveLength(1));
			writes[0]?.finish(reply("inline"));
			await vi.waitFor(() =>
				expect(writes.length > 1 || cache.isMutating() === 0).toBe(true),
			);
			expect(writes).toHaveLength(1);
			await expect(pending).resolves.toBe(true);
			expect(report).toHaveBeenCalledOnce();
			expect(cache.getQueryData(key)).toBe("refetch-1");
		} finally {
			vi.unstubAllGlobals();
			stop();
			cache.clear();
		}
	});
});

it("keeps the final server value after shuffled commits, replies and delayed refetches", async () => {
	let seed = 41;
	async function jitter() {
		seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
		await new Promise((resolve) => setTimeout(resolve, seed % 5));
	}
	let server = "initial";
	const client = createClient<TestProcedures>({
		singleFlight: { queries: [["version"]], mutations: [["users", "create"]] },
		transport: httpTransport({
			url: "/rpc",
			fetch: async (_, init) => {
				await jitter();
				if (init?.method === "GET") {
					const data = server;
					await jitter();
					return jsonResponse({ type: "ok", data });
				}
				const { input, refresh } = JSON.parse(String(init?.body));
				server = input.name;
				await jitter();
				const data = server;
				await jitter();
				return jsonResponse({
					type: "ok",
					data: { id: 1, name: input.name },
					invalidations: [{ path: ["version"] }],
					refreshed: refresh ? [{ index: 0, data }] : [],
				});
			},
		}),
	});
	const api = createTanstackQueryUtils(client, { singleFlight: true });
	const cache = freshCache();
	const options = api.version.queryOptions();
	await cache.fetchQuery(options);
	const stop = new QueryObserver(cache, options).subscribe(() => {});
	try {
		for (let round = 0; round < 20; round++) {
			await Promise.all(
				[0, 1, 2].map(async (id) => {
					await jitter();
					await new MutationObserver(
						cache,
						api.users.create.mutationOptions(),
					).mutate({ input: { name: `${round}-${id}` } });
				}),
			);
			expect(cache.getQueryData(options.queryKey)).toBe(server);
		}
	} finally {
		stop();
		cache.clear();
	}
});

it("applies a partial family response to the original entry only, then awaits the new observer's refetch", async () => {
	let post!: (response: Response) => void;
	const gets: number[] = [];
	const client = createClient<TestProcedures>({
		singleFlight: {
			queries: [["users", "get"]],
			mutations: [["users", "reset"]],
		},
		transport: httpTransport({
			url: "/rpc",
			fetch: async (target, init) => {
				if (init?.method === "POST")
					return new Promise<Response>((resolve) => {
						post = resolve;
					});
				const { id } = JSON.parse(
					new URL(target, "http://local").searchParams.get("input")!,
				);
				gets.push(id);
				return jsonResponse({ type: "ok", data: { id, name: "fetched" } });
			},
		}),
	});
	const api = createTanstackQueryUtils(client, { singleFlight: true });
	const cache = freshCache();
	const mount = (id: number) => {
		const q = api.users.get.queryOptions({
			input: { id },
			select: (user) => user.name,
		});
		cache.setQueryData(q.queryKey, { id, name: "before" });
		return new QueryObserver(cache, q).subscribe(() => {});
	};
	const stopFirst = mount(1);
	const pending = new MutationObserver(
		cache,
		api.users.reset.mutationOptions(),
	).mutate();
	await vi.waitFor(() => expect(post).toBeTypeOf("function"));
	const stopSecond = mount(2);
	post(
		jsonResponse({
			type: "ok",
			data: true,
			invalidations: [{ path: ["users", "get"] }],
			refreshed: [{ index: 0, data: { id: 1, name: "inline" } }],
		}),
	);
	await pending;
	expect(gets).toEqual([2]);
	for (const id of [1, 2])
		expect(
			cache.getQueryData(api.users.get.queryKey({ input: { id } })),
		).toEqual({ id, name: id === 1 ? "inline" : "fetched" });
	stopSecond();
	stopFirst();
	cache.clear();
});
