import {
  type ContextProvider,
  type ContextRequired,
  createClient,
  type FetchLike,
  httpTransport,
  isRspcError,
  type MutationResult,
  RspcDomainError,
  type RspcError,
  RspcFrameworkError,
  RspcMiddlewareError,
  type RspcMutationError,
  RspcTransportError,
  u64,
  withContext,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import {
  dehydrate,
  focusManager,
  hydrate,
  type InfiniteData,
  InfiniteQueryObserver,
  MutationObserver,
  onlineManager,
  QueryClient,
  type QueryFilters,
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
import { useMutation as useVueMutation, QueryClient as VueQueryClient } from "@tanstack/vue-query";
import { describe, expect, expectTypeOf, it, vi } from "vitest";
import { effectScope, nextTick, shallowRef } from "vue";

import { freshness } from "./freshness";
import {
  type CreateTanstackQueryUtilsOptions,
  createTanstackQueryUtils,
  pending as pendingMutations,
} from "./index";

type AppError = { code: "NotFound"; detail: { id: number } } | { code: "EmptyName" };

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
    transport: httpTransport({ url, fetch, subscriptions: subscriptions() }),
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
      get: (target, key) => (typeof key === "symbol" ? undefined : Reflect.get(target, key)),
    });
    expect(() => createTanstackQueryUtils(wrapped)).toThrow(/createClient.*symbol/);
  });

  it("fetches, caches, tags, and invalidates queries hierarchically without affecting unrelated queries (I6)", async () => {
    let getCalls = 0;
    const fetchMock: FetchLike = async (url) => {
      if (url.endsWith("/version")) {
        return jsonResponse({ type: "ok", data: "0.5.0" });
      }
      if (url.includes("/users.get")) {
        getCalls++;
        const input = JSON.parse(new URL(url, "http://test").searchParams.get("input")!) as {
          id: number;
        };
        return jsonResponse({
          type: "ok",
          data: { id: input.id, name: `user-${input.id}-v${getCalls}` },
        });
      }
      return jsonResponse({ type: "failure", code: "NotFound", message: "no" }, 404);
    };

    const client = testClient(fetchMock);
    const rspc = createTanstackQueryUtils(client);
    const queryClient = new QueryClient();

    // Unrelated non-rspc query in the same QueryClient
    queryClient.setQueryData(["unrelated-app-query"], "keep-fresh");

    // Null/undefined input normalize to the exact same cache key (prefixed with ["rspc"] by default)
    expect(rspc.version.queryKey()).toEqual(["rspc", "version", { type: "query" }]);
    expect(rspc.version.queryKey({ input: null })).toEqual(["rspc", "version", { type: "query" }]);

    const ver = await queryClient.fetchQuery(rspc.version.queryOptions());
    expect(ver).toBe("0.5.0");
    expect(queryClient.getQueryData(rspc.version.queryKey())).toBe("0.5.0");

    const u1 = await queryClient.fetchQuery(rspc.users.get.queryOptions({ input: { id: 1 } }));
    const u2 = await queryClient.fetchQuery(rspc.users.get.queryOptions({ input: { id: 2 } }));
    expect(u1.name).toBe("user-1-v1");
    expect(u2.name).toBe("user-2-v2");

    // DataTag lets getQueryData/setQueryData infer User directly
    const cached1 = queryClient.getQueryData(rspc.users.get.queryKey({ input: { id: 1 } }));
    expectTypeOf(cached1).toEqualTypeOf<User | undefined>();
    expect(cached1).toEqual(u1);

    // Invalidating `users` namespace marks BOTH users.get queries stale, not `version`
    await queryClient.invalidateQueries(rspc.users.pathFilter());
    expect(
      queryClient.getQueryState(rspc.users.get.queryKey({ input: { id: 1 } }))?.isInvalidated,
    ).toBe(true);
    expect(
      queryClient.getQueryState(rspc.users.get.queryKey({ input: { id: 2 } }))?.isInvalidated,
    ).toBe(true);
    expect(queryClient.getQueryState(rspc.version.queryKey())?.isInvalidated).toBe(false);

    // I6: Root `rspc.pathFilter()` invalidates all rspc queries, NOT unrelated queries!
    await queryClient.invalidateQueries(rspc.pathFilter());
    expect(queryClient.getQueryState(rspc.version.queryKey())?.isInvalidated).toBe(true);
    expect(queryClient.getQueryState(["unrelated-app-query"])?.isInvalidated).toBe(false);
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
    expect(mutOpts.mutationKey).toEqual(["rspc", "newsletter", "subscribe", { type: "mutation" }]);
    const observer = new MutationObserver(queryClient, mutOpts);
    expect(await observer.mutate({ email: "ada@example.com" })).toBe(true);
    expect(seenUrls).toEqual(["http://test/rspc/newsletter.subscribe"]);

    // N3: typo or non-util call throws a clear error instead of returning undefined silently
    expect(() => (rspc.users.get as any).queryOption()).toThrow(
      /Invalid @rspc\/tanstack-query call/,
    );
    expect(() => (rspc.users as any)()).toThrow(/Invalid @rspc\/tanstack-query call/);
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
          reject(init.signal?.reason ?? new DOMException("Aborted", "AbortError"));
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
      const input = JSON.parse(new URL(url, "http://test").searchParams.get("input")!) as {
        limit: number;
        cursor: string | null;
      };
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
      {
        type: "infinite",
        input: { limit: 2, cursor: null },
        page: { initialPageParam: null },
      },
    ]);
  });

  it("keeps pagers distinct even when their first wire inputs agree", async () => {
    const api = createTanstackQueryUtils(
      testClient(async () => jsonResponse({ type: "ok", data: "page" })),
    );
    const cache = freshCache();
    const pager = <T extends number | string>(initialPageParam: T) => ({
      input: (page: T) => String(page),
      initialPageParam,
      getNextPageParam: () => undefined,
    });
    const numbers = api.unknownInput.infiniteQueryOptions(pager(7));
    const strings = api.unknownInput.infiniteQueryOptions(pager("7"));
    expect(numbers.queryKey).toEqual(api.unknownInput.infiniteQueryKey(pager(7)));
    const [a, b] = await Promise.all([
      cache.fetchInfiniteQuery(numbers),
      cache.fetchInfiniteQuery(strings),
    ]);
    expect(a.pageParams).toEqual([7]);
    expect(b.pageParams).toEqual(["7"]);
    const partial = api.unknownInput.infiniteQueryKey({ input: "7" });
    expect(cache.getQueriesData({ queryKey: partial })).toHaveLength(2);
    cache.clear();
  });

  it("prepares the first page once, including copied parameters on refetch", async () => {
    const inputs: unknown[] = [];
    const api = createTanstackQueryUtils(
      testClient(async (url) => {
        inputs.push(JSON.parse(new URL(url).searchParams.get("input")!));
        return jsonResponse({ type: "ok", data: "page" });
      }),
    ).unknownInput;
    const initialPageParam = { cursor: 1 };
    const first = { filter: ["a"], cursor: 1 };
    const input = vi.fn(({ cursor }: typeof initialPageParam) =>
      cursor === 1 ? first : { cursor },
    );
    const options = api.infiniteQueryOptions({
      input,
      initialPageParam,
      pagerKey: "next",
      getNextPageParam: () => ({ cursor: 2 }),
    });
    initialPageParam.cursor = 3;
    first.filter.push("b");
    const pager = {
      input: () => ({ filter: ["a"], cursor: 1 }),
      initialPageParam: { cursor: 1 },
    };
    const key = api.infiniteQueryKey({ ...pager, pagerKey: "next" });
    expect(options.queryKey).toEqual(key);
    expect(options).not.toHaveProperty("pagerKey");
    const cache = freshCache();
    const data = await cache.fetchInfiniteQuery({ ...options, pages: 2 });
    expect(data.pageParams).toEqual([{ cursor: 1 }, { cursor: 2 }]);
    expectTypeOf(cache.getQueryData(key)).toEqualTypeOf<
      InfiniteData<string, { cursor: number }> | undefined
    >();
    expect(
      cache.getQueryData(api.infiniteQueryKey({ ...pager, pagerKey: "previous" })),
    ).toBeUndefined();
    const partial = api.infiniteQueryKey({ input: pager.input() });
    expectTypeOf(cache.getQueryData(partial)).toBeUnknown();
    expect(cache.getQueriesData({ queryKey: partial })).toHaveLength(1);
    const restored = freshCache();
    hydrate(restored, JSON.parse(JSON.stringify(dehydrate(cache))));
    await restored.fetchInfiniteQuery({ ...options, staleTime: 0 });
    expect(inputs).toEqual([pager.input(), { cursor: 2 }, pager.input(), { cursor: 2 }]);
    expect(input.mock.calls).toEqual([[{ cursor: 1 }], [{ cursor: 2 }], [{ cursor: 2 }]]);
    cache.clear();
    restored.clear();
  });

  it.each([true, false])(
    "isolates concurrent and hydrated stream shapes, reducer first %s",
    async (first) => {
      const ticks = createTanstackQueryUtils(
        testClient(
          async () =>
            new Response(
              'data: {"type":"ok","data":2}\n\ndata: {"type":"ok","data":3}\n\ndata: {"type":"done"}\n\n',
              { headers: { "Content-Type": "text/event-stream" } },
            ),
        ),
      ).events.ticks;
      const cache = freshCache();
      const history = ticks.streamedQueryOptions({ input: 2 });
      const sum = ticks.streamedQueryOptions({
        input: 2,
        reducerKey: "sum",
        initialValue: 0,
        reducer: (a, b) => a + b,
      });
      const latest = ticks.streamedQueryOptions({
        input: 2,
        reducerKey: "last",
        initialValue: 0,
        reducer: (_, b) => b,
      });
      const loadHistory = () => cache.fetchQuery(history);
      const loadSum = () => cache.fetchQuery(sum);
      const values = await Promise.all(
        first ? [loadSum(), loadHistory()] : [loadHistory(), loadSum()],
      );
      expect(values).toEqual(first ? [5, [2, 3]] : [[2, 3], 5]);
      expect(await cache.fetchQuery(latest)).toBe(3);
      const restored = freshCache();
      hydrate(restored, JSON.parse(JSON.stringify(dehydrate(cache))));
      expect(restored.getQueryData(sum.queryKey)).toBe(5);
      expect(restored.getQueryData(latest.queryKey)).toBe(3);
      expect(restored.getQueryData(ticks.streamedQueryKey({ input: 2 }))).toEqual([2, 3]);
      expectTypeOf(restored.getQueryData(sum.queryKey)).toEqualTypeOf<number | undefined>();
      cache.clear();
      restored.clear();
    },
  );

  it("executes mutationOptions and propagates typed RspcError", async () => {
    const client = testClient(async (_url, init) => {
      const body = JSON.parse(init?.body ?? "null").input as { name: string };
      if (!body.name) {
        return jsonResponse({ type: "error", error: { code: "EmptyName" } }, 422);
      }
      return jsonResponse({
        type: "ok",
        data: { id: 9, name: body.name },
      });
    });

    const rspc = createTanstackQueryUtils(client);
    const queryClient = new QueryClient();
    const observer = new MutationObserver(queryClient, rspc.users.create.mutationOptions());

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
    const client = testClient(async () => jsonResponse({ type: "ok", data: "ok" }));

    const tenantA = createTanstackQueryUtils(client, { baseKey: ["tenant-a"] });
    const tenantB = createTanstackQueryUtils(client, { baseKey: ["tenant-b"] });

    expect(tenantA.pathFilter()).toEqual({ queryKey: ["tenant-a"] });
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

  it("reduces an SSE chunk larger than the push queue", async () => {
    const client = testClient(
      async () =>
        new Response(
          'data: {"type":"ok","data":1}\n\n'.repeat(2048) + 'data: {"type":"done"}\n\n',
          { headers: { "content-type": "text/event-stream" } },
        ),
    );
    const options = createTanstackQueryUtils(client).events.ticks.streamedQueryOptions({
      input: 2048,
      reducerKey: "sum",
      initialValue: 0,
      reducer: (sum, n) => sum + n,
    });
    expect(await new QueryClient().fetchQuery(options)).toBe(2048);
  });

  it("streams SSE subscriptions via streamedQueryOptions with default array, custom reducer, refetchMode, skipToken, errors, and cancellation", async () => {
    let abortCount = 0;
    let callIndex = 0;

    const fetchMock: FetchLike = async (url, init) => {
      callIndex++;
      const currentCall = callIndex;
      const input = JSON.parse(new URL(url, "http://test").searchParams.get("input")!) as number;

      // Input -1 returns a mid-stream domain error.
      if (input === -1) {
        const body = new ReadableStream({
          start(controller) {
            const enc = new TextEncoder();
            controller.enqueue(enc.encode('data: {"type":"ok","data":10}\n\n'));
            controller.enqueue(
              enc.encode('data: {"type":"error","error":{"code":"EmptyName"}}\n\n'),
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
              enc.encode(`data: {"type":"ok","data":${currentCall * 10 + i}}\n\n`),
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
    const cached = queryClient.getQueryData(rspc.events.ticks.streamedQueryKey({ input: 3 }));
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
        reducerKey: "sum-100",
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
      queryClient.fetchQuery(rspc.events.ticks.streamedQueryOptions({ input: -1 })),
    ).rejects.toSatisfy(
      (err: unknown) =>
        isRspcError<AppError>(err) && err.kind === "domain" && err.error.code === "EmptyName",
    );

    // 6. Cancelling a streaming query aborts the underlying SSE fetch
    const pending = queryClient.fetchQuery(rspc.events.ticks.streamedQueryOptions({ input: 99 }));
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
      maybeId !== undefined ? { input: { id: maybeId }, select: (user) => user.name } : skipToken,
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
  expectTypeOf(iq.data).toEqualTypeOf<InfiniteData<PostPage, string | null> | undefined>();
  expectTypeOf(iq.error).toEqualTypeOf<RspcError<AppError> | null>();
  // @ts-expect-error a pager variant needs an exact page builder and parameter
  rspc.users.list.infiniteQueryKey({ pagerKey: "recent" });
  rspc.users.list.infiniteQueryKey({
    // @ts-expect-error a partial filter cannot supply a page builder
    input: (cursor: string) => ({ limit: 1, cursor }),
  });

  const siq = useSuspenseInfiniteQuery(
    rspc.users.list.infiniteQueryOptions({
      input: (cursor: string | null) => ({ limit: 10, cursor }),
      initialPageParam: null as string | null,
      getNextPageParam: (page) => page.nextCursor,
    }),
  );
  expectTypeOf(siq.data).toEqualTypeOf<InfiniteData<PostPage, string | null>>();

  // Mutation variables are the input itself. Unit inputs take none, `Option<T>` needs a choice.
  const m1 = useMutation(rspc.users.create.mutationOptions());
  m1.mutate({ name: "Ada" });
  // @ts-expect-error the input is not wrapped
  m1.mutate({ input: { name: "Ada" } });
  // @ts-expect-error a required input cannot be omitted
  m1.mutate();
  expectTypeOf(m1.data).toEqualTypeOf<User | undefined>();
  expectTypeOf(m1.error).toEqualTypeOf<RspcMutationError<AppError> | null>();

  const m2 = useMutation(rspc.users.reset.mutationOptions());
  m2.mutate();
  // @ts-expect-error a unit input takes no variables, so `onClick={m2.mutate}` does not compile
  m2.mutate({} as MouseEvent);
  // @ts-expect-error not even an explicit null
  m2.mutate(null);
  expectTypeOf(m2.data).toEqualTypeOf<boolean | undefined>();

  const m3 = useMutation(rspc.users.maybeUpdate.mutationOptions());
  // @ts-expect-error a nullable input is never omitted by accident
  m3.mutate();
  m3.mutate(null);
  m3.mutate({ note: "hi" });

  // @ts-expect-error a history key cannot claim a scalar cache value
  rspc.events.ticks.streamedQueryKey<number>({ input: 5 });
  const missingKey = {
    input: 5,
    initialValue: 0,
    reducer: (a: number, b: number) => a + b,
  };
  // @ts-expect-error custom accumulators require a stable key
  rspc.events.ticks.streamedQueryOptions(missingKey);
  // Streamed subscription query options: default array, custom reducer, skipToken, Suspense
  const st1 = useQuery(rspc.events.ticks.streamedQueryOptions({ input: 5 }));
  expectTypeOf(st1.data).toEqualTypeOf<number[] | undefined>();
  expectTypeOf(st1.error).toEqualTypeOf<RspcError<AppError> | null>();

  const st2 = useQuery(
    rspc.events.ticks.streamedQueryOptions({
      input: 5,
      reducerKey: "sum",
      initialValue: 0,
      reducer: (acc, chunk) => acc + chunk,
    }),
  );
  expectTypeOf(st2.data).toEqualTypeOf<number | undefined>();

  const stSkip = useQuery(
    rspc.events.ticks.streamedQueryOptions(maybeId !== undefined ? { input: maybeId } : skipToken),
  );
  expectTypeOf(stSkip.data).toEqualTypeOf<number[] | undefined>();

  const stSusp = useSuspenseQuery(rspc.events.ticks.streamedQueryOptions({ input: 5 }));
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
  context: { auth: "secret" };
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
      context: { auth: "secret"; tenant?: "public" };
      middlewareError: AuthMwError;
    };
    feed: AuthProcedure<"query", { cursor: string | null }, PostPage>;
    update: AuthProcedure<"mutation", { name: string }>;
    ping: AuthProcedure<"mutation">;
    stream: AuthProcedure<"subscription">;
  };
};

const testContext = {
  keys: {
    auth: { secret: true, http: "authorization" },
    tenant: { secret: false, http: "x-tenant-id" },
  },
  procedures: [
    [["ctx", "profile"], { auth: true, tenant: false }],
    [["ctx", "feed"], { auth: true }],
    [["ctx", "stream"], { auth: true }],
    [["ctx", "update"], { auth: true }],
    [["ctx", "ping"], { auth: true }],
  ],
} as const;

/** A provider whose value is its ID unless given. */
const identity = (id: string, value: ContextProvider["value"] = () => id) => ({ id, value });

describe("@rspc/tanstack-query call context & RspcMiddlewareError", () => {
  it("uses the prepared input, headers and provider for streamed reductions", async () => {
    const fetch = vi.fn<FetchLike>(
      async () =>
        new Response('data: {"type":"ok","data":2}\n\ndata: {"type":"done"}\n\n', {
          headers: { "Content-Type": "text/event-stream" },
        }),
    );
    const api = createTanstackQueryUtils(
      createClient<{
        stream: AuthProcedure<"subscription", { ids: number[] }, number>;
      }>({
        context: { keys: testContext.keys, procedures: [[["stream"], { auth: true }]] },
        transport: httpTransport({ url: "/rpc", fetch, subscriptions: subscriptions() }),
      }),
    );
    const input = { ids: [1] };
    const bindings = { auth: identity("alice") };
    const { stream } = withContext(api, bindings);
    const headers: [string, string][] = [["x-role", "reader"]];
    const options = stream.streamedQueryOptions({
      input,
      rspc: { method: "POST", headers },
      initialValue: 1,
      reducerKey: "sum-1",
      reducer: (a, b) => a + b,
    });
    input.ids.push(2);
    bindings.auth = identity("bob");
    headers[0][1] = "editor";
    expect(options.queryKey.at(-1)).toEqual({
      type: "streamed",
      input: { ids: [1] },
      context: { auth: "alice" },
      reducerKey: "sum-1",
    });
    const cache = freshCache();
    expect(await cache.fetchQuery(options)).toBe(3);
    const init = fetch.mock.calls[0][1]!;
    expect(JSON.parse(String(init.body))).toEqual({ input: { ids: [1] } });
    expect(init.headers?.get("authorization")).toBe("alice");
    expect(init.headers?.get("x-role")).toBe("reader");
    cache.clear();
  });

  it("preserves provider exceptions as local causes on TanStack unary calls", async () => {
    const cause = new Error("provider failed");
    const auth = identity("alice", () => {
      throw cause;
    });
    const fetch = vi.fn();
    const root = createTanstackQueryUtils(
      createClient<ContextTestProcedures>({
        context: testContext,
        transport: httpTransport({ url: "/rpc", fetch, subscriptions: subscriptions() }),
      }),
    );
    const api = withContext(root, { auth, tenant: null });
    const cache = freshCache();
    const expected = { kind: "transport", cause };
    await expect(cache.fetchQuery(api.ctx.profile.queryOptions())).rejects.toMatchObject(expected);
    await expect(
      cache.fetchInfiniteQuery(
        api.ctx.feed.infiniteQueryOptions({
          input: () => ({ cursor: null }),
          initialPageParam: null,
          getNextPageParam: () => undefined,
        }),
      ),
    ).rejects.toMatchObject(expected);
    await expect(
      new MutationObserver(cache, api.ctx.ping.mutationOptions()).mutate(),
    ).rejects.toMatchObject(expected);
    expect(fetch).not.toHaveBeenCalled();
    cache.clear();
  });

  it("allows Vue Query to clone options but blocks a paused write after a client switch", async () => {
    const fetch = vi.fn(async () => jsonResponse({ type: "ok", data: true }));
    const options = () => createTanstackQueryUtils(testClient(fetch)).users.reset.mutationOptions();
    const cache = new VueQueryClient();
    const scope = effectScope();
    const current = shallowRef(options());
    const mutation = scope.run(() => useVueMutation(() => current.value, cache))!;
    try {
      await expect(mutation.mutateAsync(undefined)).resolves.toBe(true);
      onlineManager.setOnline(false);
      const pending = mutation.mutateAsync(undefined);
      await vi.waitFor(() => expect(mutation.isPaused.value).toBe(true));
      current.value = options();
      await nextTick();
      const check = (async () => {
        await expect(pending).rejects.toThrow("original rspc client");
      })();
      onlineManager.setOnline(true);
      await Promise.all([cache.resumePausedMutations(), check]);
      expect(fetch).toHaveBeenCalledOnce();
    } finally {
      onlineManager.setOnline(true);
      scope.stop();
      cache.clear();
    }
  });

  it.each(["same", "headers", "client"])(
    "checks ownership on paused and hydrated writes (%s)",
    async (change) => {
      const fetch = vi.fn(async () => jsonResponse({ type: "ok", data: true }));
      const reset = () => createTanstackQueryUtils(testClient(fetch)).users.reset;
      const original = reset();
      const cache = freshCache();
      const restored = freshCache();
      onlineManager.setOnline(false);
      try {
        const observer = new MutationObserver(cache, {
          ...original.mutationOptions(),
          mutationKey: original.mutationKey(),
        });
        const pending = observer.mutate(undefined);
        await vi.waitFor(() => expect(observer.getCurrentResult().isPaused).toBe(true));
        const next = change === "client" ? reset() : original;
        const rspc = change === "headers" ? { headers: { "x-tenant": "other" } } : undefined;
        const options = next.mutationOptions<undefined>({ rspc });
        restored.setMutationDefaults([], { mutationFn: options.mutationFn });
        hydrate(restored, JSON.parse(JSON.stringify(dehydrate(cache))));
        observer.setOptions(options);
        onlineManager.setOnline(true);
        const check = (async () => {
          if (change === "same") {
            await expect(pending).resolves.toBe(true);
          } else {
            await expect(pending).rejects.toThrow("original rspc client");
          }
        })();
        await Promise.all([cache.resumePausedMutations(), restored.resumePausedMutations(), check]);
        expect(restored.getMutationCache().getAll()[0]?.state.error).toMatchObject({
          kind: "transport",
        });
        expect(fetch).toHaveBeenCalledTimes(change === "same" ? 1 : 0);
      } finally {
        onlineManager.setOnline(true);
        cache.clear();
        restored.clear();
      }
    },
  );

  it("keys caches by identity id (never tokens), rotates value() on refetch, supports skipToken, and passes mutation inputs verbatim", async () => {
    let tokenSeq = 0;
    const seenAuthHeaders: (string | null)[] = [];
    const valueSpy = vi.fn(async () => {
      tokenSeq += 1;
      return `Bearer token-${tokenSeq}`;
    });

    const mockFetch: FetchLike = async (input, init) => {
      const url = input;
      const headers = new Headers(init?.headers);
      const auth = headers.get("authorization");
      const tenant = headers.get("x-tenant-id");
      seenAuthHeaders.push(auth);

      if (url.includes("/ctx.profile")) {
        if (auth === "Bearer forbidden") {
          return jsonResponse({ type: "middleware_error", error: { code: "Forbidden" } }, 403);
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
      context: testContext,
      transport: httpTransport({ url: "/rspc", fetch: mockFetch, subscriptions: subscriptions() }),
    });
    const rspc = createTanstackQueryUtils(client);
    const queryClient = new QueryClient();

    const alice = withContext(rspc, { auth: identity("user_alice", valueSpy), tenant: "org_1" });
    const bob = withContext(rspc, {
      auth: identity("user_bob", async () => "Bearer bob-tok"),
      tenant: null,
    });

    // Key construction MUST embed stable ids and MUST NOT call value()!
    const aliceKey = alice.ctx.profile.queryKey();
    expect(aliceKey).toEqual([
      "rspc",
      "ctx",
      "profile",
      { type: "query", context: { auth: "user_alice", tenant: "org_1" } },
    ]);
    expect(valueSpy).not.toHaveBeenCalled();

    // Cache isolation across identities: Alice and Bob cache separately in one QueryClient!
    const alice1 = await queryClient.fetchQuery(alice.ctx.profile.queryOptions());
    const bob1 = await queryClient.fetchQuery(bob.ctx.profile.queryOptions());
    expect(alice1).toBe("Bearer token-1:org_1");
    expect(bob1).toBe("Bearer bob-tok:none");
    expect(queryClient.getQueryData(alice.ctx.profile.queryKey())).toBe("Bearer token-1:org_1");
    expect(queryClient.getQueryData(bob.ctx.profile.queryKey())).toBe("Bearer bob-tok:none");

    // Invalidating via the root's pathFilter covers ALL identities and calls fresh value()!
    await queryClient.invalidateQueries(rspc.ctx.pathFilter());
    const alice2 = await queryClient.fetchQuery(alice.ctx.profile.queryOptions());
    expect(alice2).toBe("Bearer token-2:org_1");
    expect(valueSpy).toHaveBeenCalledTimes(2);

    const skipped = alice.ctx.profile.queryOptions(skipToken);
    expect(skipped.queryFn).toBe(skipToken);
    expect(skipped.queryKey).toEqual(["rspc", "ctx", "profile", { type: "query", skipped: true }]);

    // streamedQueryKey & streamedQueryOptions embed context ids without calling value()
    const streamKey = alice.ctx.stream.streamedQueryKey();
    expect(streamKey).toEqual([
      "rspc",
      "ctx",
      "stream",
      { type: "streamed", reducerKey: null, context: { auth: "user_alice" } },
    ]);
    expect(valueSpy).toHaveBeenCalledTimes(2);

    const skippedStream = alice.ctx.stream.streamedQueryOptions(skipToken);
    expect(skippedStream.queryFn).toBe(skipToken);
    expect(skippedStream.queryKey).toEqual([
      "rspc",
      "ctx",
      "stream",
      { type: "streamed", skipped: true },
    ]);

    // Middleware error surfaces as RspcMiddlewareError
    const forbidden = withContext(rspc, {
      auth: identity("user_forbidden", async () => "Bearer forbidden"),
      tenant: null,
    });
    try {
      await queryClient.fetchQuery(forbidden.ctx.profile.queryOptions());
      expect.unreachable("should reject with middleware error");
    } catch (err) {
      expect(err).toBeInstanceOf(RspcMiddlewareError);
      if (isRspcError<AppError, AuthMwError>(err) && err.kind === "middleware") {
        expect(err.status).toBe(403);
        expect(err.error).toEqual({ code: "Forbidden" });
      }
    }

    const updateMut = new MutationObserver(queryClient, bob.ctx.update.mutationOptions());
    expect(await updateMut.mutate({ name: "Grace" })).toBe("Bearer bob-tok:Grace");
    const pingMut = new MutationObserver(queryClient, bob.ctx.ping.mutationOptions());
    expect(await pingMut.mutate()).toBe("pong:Bearer bob-tok");

    // Context-free mutation whose input happens to have `{ input, context: { auth: null } }`
    // is passed through untouched with zero shape guessing!
    const echoMut = new MutationObserver(queryClient, rspc.publicEchoEnvelope.mutationOptions());
    const trickyPayload = { input: "hello", context: { auth: null } } as const;
    expect(await echoMut.mutate(trickyPayload)).toEqual(trickyPayload);
  });

  it("enforces compile-time context + RspcMiddlewareError types with @tanstack/react-query v5", () => {
    expect(typeof useCtxTypeChecks).toBe("function");
  });
});

// Compile-time check only — never executes React hooks outside a component.
function useCtxTypeChecks(
  rspc: ReturnType<typeof createTanstackQueryUtils<ContextTestProcedures>>,
  auth: ContextProvider,
  maybeAuth: ContextProvider | undefined,
  maybeTenant: string | null | undefined,
  cache: QueryClient,
) {
  const ready = withContext(rspc, { auth, tenant: null });
  const loading = withContext(rspc, { auth: maybeAuth, tenant: null });
  const session = withContext(rspc, { auth });

  // A definite view -> RspcError<AppError, AuthMwError> | null, compatible with useSuspenseQuery
  const q = useQuery(ready.ctx.profile.queryOptions());
  expectTypeOf(q.data).toEqualTypeOf<string | undefined>();
  expectTypeOf(q.error).toEqualTypeOf<RspcError<AppError, AuthMwError> | null>();
  const sq = useSuspenseQuery(ready.ctx.profile.queryOptions());
  expectTypeOf(sq.data).toEqualTypeOf<string>();

  // A view that may still wait works in useQuery and preserves `select` inference
  const waiting = useQuery(
    loading.ctx.profile.queryOptions({ select: (s) => s.length, staleTime: 60_000 }),
  );
  expectTypeOf(waiting.data).toEqualTypeOf<number | undefined>();
  expectTypeOf(waiting.error).toEqualTypeOf<RspcError<AppError, AuthMwError> | null>();
  useQuery(withContext(session, { tenant: maybeTenant }).ctx.profile.queryOptions());

  // @ts-expect-error a view that may wait cannot suspend
  useSuspenseQuery(loading.ctx.profile.queryOptions());
  // @ts-expect-error useSuspenseQuery rejects skipToken
  useSuspenseQuery(ready.ctx.profile.queryOptions(skipToken));
  // Public procedures do not care
  useSuspenseQuery(loading.publicInfo.queryOptions());

  expectTypeOf(rspc.ctx.profile.queryOptions).toEqualTypeOf<ContextRequired<"auth" | "tenant">>();
  // @ts-expect-error auth and tenant were never bound
  rspc.ctx.profile.queryOptions();
  // @ts-expect-error an optional key still needs an explicit choice
  session.ctx.profile.queryOptions();
  // @ts-expect-error exact keys identify one entry
  session.ctx.profile.queryKey();
  // @ts-expect-error a plain token could leak into query keys
  withContext(rspc, { auth: "Bearer raw" });
  // @ts-expect-error a required key known to be absent can never be sent
  withContext(rspc, { auth: null, tenant: null }).ctx.profile.queryOptions();
  // @ts-expect-error there is no per-call context
  ready.ctx.profile.queryOptions({ context: { auth } });
  // Filters may stay partial
  void cache.invalidateQueries(rspc.ctx.profile.queryFilter());
  void cache.invalidateQueries(session.ctx.profile.pathFilter());

  // Infinite queries behave the same
  const pager = {
    input: (cursor: string | null) => ({ cursor }),
    initialPageParam: null as string | null,
    getNextPageParam: (p: PostPage) => p.nextCursor,
  };
  const waitingInf = useInfiniteQuery(loading.ctx.feed.infiniteQueryOptions(pager));
  expectTypeOf(waitingInf.data).toEqualTypeOf<InfiniteData<PostPage, string | null> | undefined>();
  useSuspenseInfiniteQuery(ready.ctx.feed.infiniteQueryOptions(pager));
  // @ts-expect-error a view that may wait cannot suspend
  useSuspenseInfiniteQuery(loading.ctx.feed.infiniteQueryOptions(pager));
  ready.ctx.feed.infiniteQueryOptions(skipToken);
  // @ts-expect-error auth was never bound
  rspc.ctx.feed.infiniteQueryOptions(pager);

  // Mutations take the input itself
  const mUpdate = useMutation(ready.ctx.update.mutationOptions());
  mUpdate.mutate({ name: "Ada" });
  expectTypeOf(mUpdate.error).toEqualTypeOf<RspcMutationError<AppError, AuthMwError> | null>();
  const mPing = useMutation(loading.ctx.ping.mutationOptions());
  mPing.mutate();
  // @ts-expect-error auth was never bound
  rspc.ctx.update.mutationOptions();
  ready.ctx.update.mutationOptions({
    onMutate: (input) => ({ was: input.name }),
    onError: (_error, input, result) => {
      expectTypeOf(input).toEqualTypeOf<{ name: string }>();
      expectTypeOf(result?.was).toEqualTypeOf<string | undefined>();
    },
  });

  // Streamed queries and subscriptions
  const sqStream = useQuery(ready.ctx.stream.streamedQueryOptions());
  expectTypeOf(sqStream.data).toEqualTypeOf<string[] | undefined>();
  expectTypeOf(sqStream.error).toEqualTypeOf<RspcError<AppError, AuthMwError> | null>();
  useSuspenseQuery(ready.ctx.stream.streamedQueryOptions());
  // @ts-expect-error a view that may wait cannot suspend
  useSuspenseQuery(loading.ctx.stream.streamedQueryOptions());
  // @ts-expect-error auth was never bound
  rspc.ctx.stream.streamedQueryOptions();
  // @ts-expect-error auth was never bound
  rspc.ctx.stream.subscribe();
  ready.ctx.stream.subscribe(skipToken);
  loading.ctx.stream.subscribe({ onData: () => {} });
}

describe("server-directed invalidation", () => {
  function reply(data: unknown, tags: string[]): FetchLike {
    return async () => jsonResponse({ type: "ok", data, change: { tags } });
  }

  async function runInvalidation(
    cache: QueryClient,
    stale: (readonly unknown[])[],
    fresh: (readonly unknown[])[],
    mutate: () => Promise<unknown>,
  ) {
    for (const key of [...stale, ...fresh]) cache.setQueryData(key, "seed");
    await mutate();
    return {
      staleInvalidated: stale.map((key) => cache.getQueryState(key)?.isInvalidated),
      freshInvalidated: fresh.map((key) => cache.getQueryState(key)?.isInvalidated),
    };
  }

  it("distinguishes tagged queries, base keys, skipToken and stream kinds", async () => {
    const client = createClient<TestProcedures>({
      freshness: {
        queries: [
          { path: ["anyInput"], reads: ["Any"] },
          { path: ["users", "list"], reads: ["Users/List"] },
          { path: ["version"], reads: ["Version"] },
        ],
      },
      transport: httpTransport({
        url: "/rspc",
        subscriptions: subscriptions(),
        fetch: async (url, init) => {
          if (init?.method === "POST") {
            return jsonResponse({
              type: "ok",
              data: true,
              change: { tags: ["Any", "Users/1", "Users/List"] },
            });
          }
          const input = JSON.parse(new URL(url, "http://local").searchParams.get("input")!);
          return jsonResponse({
            type: "ok",
            data: { id: input.id, name: `u-${input.id}` },
            fresh: { etag: `u-${input.id}`, tags: [`Users/${input.id}`] },
          });
        },
      }),
    });
    const cache = new QueryClient();
    const rspc = createTanstackQueryUtils(client, {
      baseKey: ["test", 1],
      freshness: freshness(),
    });
    const list = { limit: 1, cursor: null };
    const u1Opts = rspc.users.get.queryOptions({ input: { id: 1 } });
    const u2Opts = rspc.users.get.queryOptions({ input: { id: 2 } });
    await cache.fetchQuery(u1Opts);
    await cache.fetchQuery(u2Opts);
    const stale = [
      rspc.anyInput.queryKey(),
      u1Opts.queryKey,
      rspc.users.list.queryKey({ input: list }),
      rspc.users.list.infiniteQueryKey({ input: list }),
    ];
    const fresh = [
      u2Opts.queryKey,
      rspc.version.queryKey(),
      rspc.events.ticks.streamedQueryKey({ input: 1 }),
      rspc.users.list.queryOptions(skipToken).queryKey,
      createTanstackQueryUtils(client, { freshness: freshness() }).users.list.queryKey({
        input: list,
      }),
    ];
    const { staleInvalidated, freshInvalidated } = await runInvalidation(cache, stale, fresh, () =>
      new MutationObserver(cache, rspc.users.reset.mutationOptions()).mutate(undefined),
    );
    expect(staleInvalidated).toEqual(stale.map(() => true));
    expect(freshInvalidated).toEqual(fresh.map(() => false));
  });

  it("matches public and same-user queries and skips missing or different identities", async () => {
    const client = createClient<ContextTestProcedures>({
      context: testContext,
      freshness: {
        queries: [
          { path: ["publicInfo"], reads: ["Public"] },
          { path: ["ctx", "feed"], reads: ["Feed"] },
          { path: ["ctx", "profile"], reads: ["Profile"] },
        ],
      },
      transport: httpTransport({
        url: "/rspc",
        subscriptions: subscriptions(),
        fetch: reply("saved", ["Public", "Feed", "Profile"]),
      }),
    });
    const cache = new QueryClient();
    const rspc = createTanstackQueryUtils(client, { freshness: freshness() });
    const alice = withContext(rspc, { auth: identity("alice"), tenant: null });
    const feed = (view: Pick<typeof alice, "ctx">) =>
      view.ctx.feed.queryKey({ input: { cursor: null } });
    const stale = [rspc.publicInfo.queryKey(), feed(alice)];
    const fresh = [
      feed(withContext(alice, { auth: identity("bob") })),
      alice.ctx.profile.queryKey(),
      withContext(alice, { tenant: "org_1" }).ctx.profile.queryKey(),
    ];
    const { staleInvalidated, freshInvalidated } = await runInvalidation(cache, stale, fresh, () =>
      new MutationObserver(cache, alice.ctx.ping.mutationOptions()).mutate(),
    );
    expect(staleInvalidated).toEqual(stale.map(() => true));
    expect(freshInvalidated).toEqual(fresh.map(() => false));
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
  const versionFreshness = {
    queries: [{ path: ["version"], reads: ["Version"] }],
  };
  const reply = (value: string) =>
    jsonResponse({
      type: "ok",
      data: true,
      change: { tags: ["Version"] },
      refreshed: [{ index: 0, data: value, fresh: { etag: `v-${value}`, tags: ["Version"] } }],
    });

  function setup(
    options: CreateTanstackQueryUtilsOptions = { freshness: freshness({ singleFlight: true }) },
    metadata = true,
  ) {
    const writes: {
      body: { refresh?: unknown[] };
      finish: (value: Response) => void;
    }[] = [];
    let reads = 0;
    const client = createClient<TestProcedures>({
      freshness: versionFreshness,
      ...(metadata ? { singleFlight } : {}),
      transport: httpTransport({
        url: "/rpc",
        subscriptions: subscriptions(),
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
      new MutationObserver(cache, api.newsletter.subscribe.mutationOptions()).mutate({
        email: "user@example.org",
      });
    return { writes, cache, key, stop, write, subscribe };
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
        { freshness: freshness({ singleFlight: policy }) },
        metadata,
      );
      try {
        const pending = write();
        await vi.waitFor(() => expect(writes).toHaveLength(1), { interval: 1 });
        expect(writes[0].body).toEqual(
          inline
            ? {
                input: null,
                refresh: [{ path: ["version"], input: null }],
                maxReads: 1,
              }
            : { input: null },
        );
        writes[0].finish(reply("inline"));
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
        const save = writes[first ? 1 : 0];
        const other = writes[first ? 0 : 1];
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

  it("honors unexpected change metadata even if bindings classified a mutation as non-invalidating", async () => {
    const { writes, cache, key, stop, subscribe } = setup();
    try {
      const other = subscribe();
      await vi.waitFor(() => expect(writes).toHaveLength(1));
      writes[0].finish(reply("unrequested"));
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
        subscriptions: subscriptions(),
        fetch: async (_, init) => {
          bodies.push(JSON.parse(String(init?.body)));
          return jsonResponse({ type: "ok", data: true });
        },
      }),
    });
    const api = createTanstackQueryUtils(client, {
      freshness: freshness({ singleFlight: { maxCandidates: 2, maxReads: 1, timeoutMs: 40 } }),
    });
    const cache = freshCache();
    const stops = [1, 2, 3].map((id) => {
      const q = api.users.get.queryOptions({
        input: { id },
        rspc: id === 2 ? {} : { headers: {} },
      });
      cache.setQueryData(q.queryKey, { id, name: "Ada" }, { updatedAt: 100 + id });
      return new QueryObserver(cache, q).subscribe(() => {});
    });
    try {
      for (const rspc of [{}, { headers: new Headers() }, { headers: { "x-role": "other" } }]) {
        await new MutationObserver(cache, api.users.reset.mutationOptions({ rspc })).mutate();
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
      expect(writes[0]?.body.refresh).toEqual([{ path: ["version"], input: null }]);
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

  it("keeps the key, fetch and offer together and rechecks the owner on reply", async () => {
    const posted = Promise.withResolvers<unknown>();
    const response = Promise.withResolvers<Response>();
    const reads: unknown[] = [];
    const client = createClient<ContextTestProcedures>({
      context: testContext,
      freshness: {
        queries: [{ path: ["ctx", "feed"], reads: ["Feed"] }],
      },
      singleFlight: {
        queries: [["ctx", "feed"]],
        mutations: [["ctx", "ping"]],
      },
      transport: httpTransport({
        url: "/rpc",
        subscriptions: subscriptions(),
        fetch: async (url, init) => {
          if (url.endsWith("/ctx.ping")) {
            posted.resolve(JSON.parse(String(init?.body)));
            return response.promise;
          }
          const auth = init?.headers?.get("authorization");
          reads.push([
            init?.method,
            auth,
            init?.headers?.get("x-role"),
            JSON.parse(new URL(url, "http://local").searchParams.get("input")!),
          ]);
          return jsonResponse({
            type: "ok",
            data: { items: [auth], nextCursor: null },
          });
        },
      }),
    });
    const root = createTanstackQueryUtils(client, {
      freshness: freshness({ singleFlight: true }),
    });
    const bindings = { auth: identity("alice", () => "first") };
    const api = withContext(root, bindings).ctx;
    const input = { cursor: "original" };
    const getInput = vi.fn(() => input);
    const rspc = {
      headers: new Headers(),
      method: undefined as "POST" | undefined,
    };
    const options = api.feed.queryOptions({
      get input() {
        return getInput();
      },
      rspc,
    });
    input.cursor = "changed";
    bindings.auth = identity("alice", () => "second");
    rspc.headers.set("x-role", "other");
    rspc.method = "POST";
    const original = { cursor: "original" };
    expect(options.queryKey).toEqual(api.feed.queryKey({ input: original }));
    const cache = freshCache();
    await cache.fetchQuery(options);
    const observer = new QueryObserver(cache, options);
    const stop = observer.subscribe(() => {});
    try {
      const pending = new MutationObserver(cache, api.ping.mutationOptions()).mutate();
      const request = { path: ["ctx", "feed"], input: original };
      expect(await posted.promise).toEqual({ input: null, refresh: [request] });
      // Same public ID and cache key with a recreated provider (e.g. Clerk getToken re-render):
      // SFM still applies inline in 1 RTT without issuing a redundant refetch.
      const recreated = withContext(root, bindings).ctx.feed;
      observer.setOptions(recreated.queryOptions({ input: original }));
      response.resolve(
        jsonResponse({
          type: "ok",
          data: "done",
          change: { tags: ["Feed"] },
          refreshed: [
            {
              index: 0,
              data: { items: ["inline"], nextCursor: null },
              fresh: { etag: "feed-1", tags: ["Feed"] },
            },
          ],
        }),
      );
      await pending;
      expect(getInput).toHaveBeenCalledOnce();
      expect(reads).toEqual([["GET", "first", null, original]]);
      expect(cache.getQueryData(options.queryKey)?.items).toEqual(["inline"]);
    } finally {
      stop();
      cache.clear();
    }
  });

  it("matches SFM eligibility by canonical public context IDs, query ownership, and opt-outs", async () => {
    const offers: unknown[] = [];
    const transport = httpTransport({
      url: "/rpc",
      subscriptions: subscriptions(),
      fetch: async (_, init) => {
        if (init?.method === "POST") offers.push(JSON.parse(String(init.body)).refresh);
        return jsonResponse({ type: "ok", data: "ok" });
      },
    });
    const make = () =>
      createClient<ContextTestProcedures>({
        transport,
        context: testContext,
        singleFlight: {
          queries: [
            ["ctx", "feed"],
            ["ctx", "profile"],
          ],
          mutations: [["ctx", "ping"]],
        },
      });
    const client = make();
    const utils = (from = client, inline = true) =>
      createTanstackQueryUtils(from, { freshness: freshness({ singleFlight: inline }) });
    const cache = freshCache();
    const same = (value = "same") => identity("same", () => value);
    const api = withContext(utils(), { auth: same(), tenant: null });
    const feed = { input: { cursor: null } };
    const mount = async (options: ReturnType<typeof api.ctx.feed.queryOptions>) => {
      const stop = new QueryObserver(cache, options).subscribe(() => {});
      await cache.fetchQuery(options);
      return stop;
    };
    const ping = (auth = same(), inline = true) =>
      new MutationObserver(
        cache,
        withContext(utils(client, inline), { auth }).ctx.ping.mutationOptions(),
      ).mutate();
    const stop = await mount(api.ctx.feed.queryOptions(feed));
    await ping();
    // Recreated provider with same public ID stays SFM-eligible.
    await ping(same("rotated"));
    // Distinct public ID (e.g. different user or permission scope) is excluded from SFM.
    await ping(identity("other"));
    await ping(same(), false);
    stop();
    // Query with explicit `tenant: null` is NOT eligible when the mutation does not declare it.
    const stopProfile = new QueryObserver(cache, api.ctx.profile.queryOptions()).subscribe(
      () => {},
    );
    await cache.fetchQuery(api.ctx.profile.queryOptions());
    await ping();
    stopProfile();
    for (const options of [
      api.ctx.feed.queryOptions({ ...feed, singleFlight: false }),
      api.ctx.feed.queryOptions({
        ...feed,
        rspc: { headers: { "x-role": "other" } },
      }),
      withContext(utils(make()), { auth: same() }).ctx.feed.queryOptions(feed),
    ]) {
      const unmount = await mount(options);
      await ping();
      unmount();
    }
    expect(offers).toEqual([
      [{ path: ["ctx", "feed"], input: { cursor: null } }],
      [{ path: ["ctx", "feed"], input: { cursor: null } }],
      undefined,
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
      await vi.waitFor(() => expect(writes.length > 1 || cache.isMutating() === 0).toBe(true));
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
    freshness: { queries: [{ path: ["version"], reads: ["Version"] }] },
    singleFlight: { queries: [["version"]], mutations: [["users", "create"]] },
    transport: httpTransport({
      url: "/rpc",
      subscriptions: subscriptions(),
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
          change: { tags: ["Version"] },
          refreshed: refresh
            ? [{ index: 0, data, fresh: { etag: `v-${data}`, tags: ["Version"] } }]
            : [],
        });
      },
    }),
  });
  const api = createTanstackQueryUtils(client, {
    freshness: freshness({ singleFlight: true }),
  });
  const cache = freshCache();
  const options = api.version.queryOptions();
  await cache.fetchQuery(options);
  const stop = new QueryObserver(cache, options).subscribe(() => {});
  try {
    for (let round = 0; round < 20; round++) {
      await Promise.all(
        [0, 1, 2].map(async (id) => {
          await jitter();
          await new MutationObserver(cache, api.users.create.mutationOptions()).mutate({
            name: `${round}-${id}`,
          });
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
    freshness: { queries: [{ path: ["users", "get"], reads: ["Users"] }] },
    singleFlight: {
      queries: [["users", "get"]],
      mutations: [["users", "reset"]],
    },
    transport: httpTransport({
      url: "/rpc",
      subscriptions: subscriptions(),
      fetch: async (target, init) => {
        if (init?.method === "POST")
          return new Promise<Response>((resolve) => {
            post = resolve;
          });
        const { id } = JSON.parse(new URL(target, "http://local").searchParams.get("input")!);
        gets.push(id);
        return jsonResponse({ type: "ok", data: { id, name: "fetched" } });
      },
    }),
  });
  const api = createTanstackQueryUtils(client, {
    freshness: freshness({ singleFlight: true }),
  });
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
  const pending = new MutationObserver(cache, api.users.reset.mutationOptions()).mutate();
  await vi.waitFor(() => expect(post).toBeTypeOf("function"));
  const stopSecond = mount(2);
  post(
    jsonResponse({
      type: "ok",
      data: true,
      change: { tags: ["Users"] },
      refreshed: [
        { index: 0, data: { id: 1, name: "inline" }, fresh: { etag: "u1", tags: ["Users"] } },
      ],
    }),
  );
  await pending;
  expect(gets).toEqual([2]);
  for (const id of [1, 2])
    expect(cache.getQueryData(api.users.get.queryKey({ input: { id } }))).toEqual({
      id,
      name: id === 1 ? "inline" : "fetched",
    });
  stopSecond();
  stopFirst();
  cache.clear();
});

describe("loader reconciliation", () => {
  function fixture() {
    const reads: ReturnType<typeof Promise.withResolvers<Response>>[] = [];
    const cache = freshCache();
    const client = testClient(async (url) => {
      if (url.endsWith("/users.reset"))
        return jsonResponse({
          type: "ok",
          data: true,
          change: { tags: ["Version"] },
        });
      const read = Promise.withResolvers<Response>();
      reads.push(read);
      return read.promise;
    });
    const utils = createTanstackQueryUtils(client);
    const opts = utils.version.queryOptions({ retry: false, staleTime: 0 });
    const write = (onSuccess?: () => void) =>
      new MutationObserver(cache, utils.users.reset.mutationOptions({ onSuccess })).mutate(
        undefined,
      );
    return { cache, opts, write, reads };
  }
  it.each([false, true])(
    "replaces a pending loader before onSuccess, observed %s",
    async (observed) => {
      const { cache, opts, write, reads } = fixture();
      const loader = cache.fetchQuery(opts);
      const unsubscribe = observed ? new QueryObserver(cache, opts).subscribe(() => {}) : undefined;
      try {
        await vi.waitFor(() => expect(reads).toHaveLength(1));
        const writing = write(() => expect(cache.getQueryData(opts.queryKey)).toBe("new"));
        await vi.waitFor(() => expect(reads).toHaveLength(2));
        reads[1]?.resolve(jsonResponse({ type: "ok", data: "new" }));
        await writing;
        await expect(loader).resolves.toBe("new");
        expect(reads).toHaveLength(2);
      } finally {
        reads[0]?.resolve(jsonResponse({ type: "ok", data: "old" }));
        unsubscribe?.();
        cache.clear();
      }
    },
  );
  it.each([false, true])("follows two replacements with existing data %s", async (seed) => {
    const { cache, opts, write, reads } = fixture();
    if (seed) cache.setQueryData(opts.queryKey, "seed");
    const loader = cache.fetchQuery(opts);
    await vi.waitFor(() => expect(reads).toHaveLength(1));
    const a = write();
    await vi.waitFor(() => expect(reads).toHaveLength(2));
    const b = write();
    await vi.waitFor(() => expect(reads).toHaveLength(3));
    const second = cache.fetchQuery(opts);
    reads[2]?.resolve(jsonResponse({ type: "ok", data: "latest" }));
    await expect(Promise.all([loader, second, a, b])).resolves.toEqual([
      "latest",
      "latest",
      true,
      true,
    ]);
    for (const read of reads.slice(0, 2)) read.resolve(jsonResponse({ type: "ok", data: "old" }));
    expect(cache.getQueryData(opts.queryKey)).toBe("latest");
    cache.clear();
  });
  it("does not revive a removed loader or reject a confirmed write", async () => {
    const { cache, opts, write, reads } = fixture();
    const loader = cache.fetchQuery(opts).catch(() => undefined);
    await vi.waitFor(() => expect(reads).toHaveLength(1));
    const writing = write();
    await vi.waitFor(() => expect(reads).toHaveLength(2));
    cache.removeQueries({ queryKey: opts.queryKey });
    for (const read of reads) read.resolve(jsonResponse({ type: "ok", data: "old" }));
    await expect(writing).resolves.toBe(true);
    await loader;
    expect(cache.getQueryState(opts.queryKey)).toBeUndefined();
  });
  it("sends a replacement failure to the loader without rejecting the write", async () => {
    const { cache, opts, write, reads } = fixture();
    const loader = cache.fetchQuery(opts);
    await vi.waitFor(() => expect(reads).toHaveLength(1));
    const writing = write();
    await vi.waitFor(() => expect(reads).toHaveLength(2));
    reads[1]?.resolve(jsonResponse({ type: "error", error: { code: "EmptyName" } }, 422));
    await expect(loader).rejects.toMatchObject({ kind: "domain" });
    await expect(writing).resolves.toBe(true);
    reads[0]?.resolve(jsonResponse({ type: "ok", data: "old" }));
    cache.clear();
  });

  it.each([false, true])(
    "recovers when an in-flight read resolves in the same JS turn as mutation invalidation (disabled %s)",
    async (disabled) => {
      // Sweep relative microtask offsets (-3..3) so whichever turn aligns
      // retryer.resolve right before executeMutation's cancel() (before
      // Query.fetch commits setData) is exercised deterministically.
      for (const offset of [-3, -2, -1, 0, 1, 2, 3]) {
        let readCount = 0;
        const firstRead = Promise.withResolvers<string>();
        const writeReply = Promise.withResolvers<MutationResult>();
        const client = createClient<TestProcedures>({
          transport: {
            query: () => {
              readCount++;
              return readCount === 1 ? firstRead.promise : Promise.resolve("fresh");
            },
            mutation: () => writeReply.promise,
            subscription: () => ({ unsubscribe() {} }),
          },
        });
        const utils = createTanstackQueryUtils(client);
        const cache = freshCache();
        const opts = utils.version.queryOptions({
          retry: false,
          staleTime: Infinity,
          enabled: !disabled,
        });
        const stop = new QueryObserver(cache, opts).subscribe(() => {});
        try {
          const loader = cache.fetchQuery(opts);
          expect(readCount).toBe(1);
          const writing = new MutationObserver(cache, utils.users.reset.mutationOptions()).mutate(
            undefined,
          );

          const resolveRead = () => firstRead.resolve("stale");
          const resolveWrite = () =>
            writeReply.resolve({
              data: true,
              change: { tags: ["Version"], evict: [] },
              refreshed: [],
            });
          const after = (hops: number, fn: () => void) => {
            void (async () => {
              for (let i = 0; i < hops; i++) await Promise.resolve();
              fn();
            })();
          };
          if (offset >= 0) {
            resolveRead();
            after(offset, resolveWrite);
          } else {
            resolveWrite();
            after(-offset, resolveRead);
          }

          await writing;
          if (disabled) {
            await loader.catch(() => undefined);
            expect(readCount).toBe(1);
            expect(cache.getQueryState(opts.queryKey)?.isInvalidated).toBe(true);
          } else {
            await loader;
            expect(readCount).toBe(2);
            expect(cache.getQueryData(opts.queryKey)).toBe("fresh");
            expect(cache.getQueryState(opts.queryKey)?.isInvalidated).toBe(false);
          }
        } finally {
          stop();
          cache.clear();
        }
      }
    },
  );
});

describe("infinite query fetchNextPage invalidation", () => {
  it("preserves staleness when fetchNextPage runs on an invalidated inactive infinite query", async () => {
    let version = 1;
    const client = testClient(async (url) => {
      if (url.endsWith("/users.reset")) {
        version = 2;
        return jsonResponse({
          type: "ok",
          data: true,
          change: { tags: ["Users/List"] },
        });
      }
      const input = JSON.parse(new URL(url, "http://local").searchParams.get("input")!) as {
        limit: number;
        cursor: string | null;
      };
      const page = input.cursor === null ? 0 : Number(input.cursor);
      return jsonResponse({
        type: "ok",
        data: {
          items: [`v${version}-p${page}`],
          nextCursor: page < 2 ? String(page + 1) : null,
        },
      });
    });
    const api = createTanstackQueryUtils(client);
    const cache = freshCache();
    const opts = api.users.list.infiniteQueryOptions({
      input: (cursor: string | null) => ({ limit: 1, cursor }),
      initialPageParam: null as string | null,
      getNextPageParam: (last) => last.nextCursor,
      staleTime: Infinity,
    });
    try {
      await cache.fetchInfiniteQuery(opts);
      expect(cache.getQueryData<InfiniteData<PostPage>>(opts.queryKey)?.pages).toEqual([
        { items: ["v1-p0"], nextCursor: "1" },
      ]);

      // Mutation invalidates the inactive infinite query.
      await new MutationObserver(cache, api.users.reset.mutationOptions()).mutate(undefined);
      expect(cache.getQueryState(opts.queryKey)?.isInvalidated).toBe(true);

      // Fetching the next page appends v2-p1 on top of stale v1-p0;
      // earlier pages remain stale so isInvalidated MUST stay true.
      const query = cache.getQueryCache().find({ queryKey: opts.queryKey })!;
      await query.fetch(undefined, {
        meta: { fetchMore: { direction: "forward" } },
      });
      expect(cache.getQueryData<InfiniteData<PostPage>>(opts.queryKey)?.pages).toEqual([
        { items: ["v1-p0"], nextCursor: "1" },
        { items: ["v2-p1"], nextCursor: "2" },
      ]);
      expect(cache.getQueryState(opts.queryKey)?.isInvalidated).toBe(true);

      // A full refetch refreshes all pages and clears staleness.
      await cache.fetchInfiniteQuery(opts);
      expect(cache.getQueryData<InfiniteData<PostPage>>(opts.queryKey)?.pages).toEqual([
        { items: ["v2-p0"], nextCursor: "1" },
        { items: ["v2-p1"], nextCursor: "2" },
      ]);
      expect(cache.getQueryState(opts.queryKey)?.isInvalidated).toBe(false);
    } finally {
      cache.clear();
    }
  });

  it("refreshes stale earlier pages when fetchNextPage supersedes an active invalidation refetch", async () => {
    let version = 1;
    let holdFirstRefetch: ReturnType<typeof Promise.withResolvers<Response>> | undefined;
    const client = testClient(async (url) => {
      if (url.endsWith("/users.reset")) {
        version = 2;
        return jsonResponse({
          type: "ok",
          data: true,
          change: { tags: ["Users/List"] },
        });
      }
      const input = JSON.parse(new URL(url, "http://local").searchParams.get("input")!) as {
        limit: number;
        cursor: string | null;
      };
      const page = input.cursor === null ? 0 : Number(input.cursor);
      if (version === 2 && page === 0 && !holdFirstRefetch) {
        holdFirstRefetch = Promise.withResolvers<Response>();
        return holdFirstRefetch.promise;
      }
      return jsonResponse({
        type: "ok",
        data: {
          items: [`v${version}-p${page}`],
          nextCursor: page < 2 ? String(page + 1) : null,
        },
      });
    });
    const api = createTanstackQueryUtils(client);
    const cache = freshCache();
    const opts = api.users.list.infiniteQueryOptions({
      input: (cursor: string | null) => ({ limit: 1, cursor }),
      initialPageParam: null as string | null,
      getNextPageParam: (last) => last.nextCursor,
      staleTime: Infinity,
    });
    const observer = new InfiniteQueryObserver(cache, opts);
    const stop = observer.subscribe(() => {});
    try {
      await vi.waitFor(() =>
        expect(observer.getCurrentResult().data?.pages).toEqual([
          { items: ["v1-p0"], nextCursor: "1" },
        ]),
      );
      const writing = new MutationObserver(cache, api.users.reset.mutationOptions()).mutate(
        undefined,
      );
      await vi.waitFor(() => expect(holdFirstRefetch).toBeDefined());

      // User clicks "load more" while the full invalidation refetch is in flight;
      // fetchNextPage cancels the full refetch and commits stale page 0 + new page 1.
      await observer.fetchNextPage();
      holdFirstRefetch?.resolve(
        jsonResponse({
          type: "ok",
          data: { items: ["v2-p0"], nextCursor: "1" },
        }),
      );
      await writing;

      // Adapter detects fetchMore committed while invalidated and triggers a full refresh.
      await vi.waitFor(() =>
        expect(observer.getCurrentResult().data?.pages).toEqual([
          { items: ["v2-p0"], nextCursor: "1" },
          { items: ["v2-p1"], nextCursor: "2" },
        ]),
      );
      expect(cache.getQueryState(opts.queryKey)?.isInvalidated).toBe(false);
    } finally {
      stop();
      cache.clear();
    }
  });
});

describe("context views", () => {
  function root(fetch: FetchLike, withSingleFlight = false) {
    return createClient<ContextTestProcedures>({
      context: testContext,
      ...(withSingleFlight
        ? {
            freshness: { queries: [{ path: ["ctx", "feed"], reads: ["Feed"] }] },
            singleFlight: {
              queries: [["ctx", "feed"]],
              mutations: [["ctx", "ping"]],
            },
          }
        : {}),
      transport: httpTransport({ url: "/rpc", fetch, subscriptions: subscriptions() }),
    });
  }

  it("binds clients and utils alike, and reads see only the keys they declare", async () => {
    const requests: Headers[] = [];
    const client = root(async (_, init) => {
      requests.push(new Headers(init?.headers));
      return jsonResponse({ type: "ok", data: "done" });
    });
    const value = vi.fn(() => "secret");
    const bindings = { auth: identity("alice", value) };
    const config = { baseKey: ["app"] };
    const unbound = createTanstackQueryUtils(client, config);
    const api = withContext(withContext(unbound, bindings), { tenant: "org" });
    const viaClient = createTanstackQueryUtils(
      withContext(client, { ...bindings, tenant: "org" }),
      config,
    );
    // A namespace can be bound on its own.
    const nested = withContext(unbound.ctx, { ...bindings, tenant: "org" });
    const cache = freshCache();
    bindings.auth = identity("bob");
    const opts = api.ctx.profile.queryOptions();
    expect(opts.queryKey).toEqual([
      "app",
      "ctx",
      "profile",
      { type: "query", context: { auth: "alice", tenant: "org" } },
    ]);
    expect(viaClient.ctx.profile.queryKey()).toEqual(opts.queryKey);
    expect(nested.profile.queryKey()).toEqual(opts.queryKey);
    expect(api.publicInfo.queryKey()).toEqual(unbound.publicInfo.queryKey());
    expect(api.ctx.profile.queryFilter().queryKey).toEqual(opts.queryKey);
    for (const key of [
      api.ctx.stream.subscriptionKey(),
      api.ctx.stream.streamedQueryOptions().queryKey,
      api.ctx.feed.infiniteQueryKey(),
    ]) {
      expect(key.at(-1)).toHaveProperty("context", { auth: "alice" });
    }
    // A write sees only the keys it declares too, so an unrelated key cannot reset it.
    expect(api.ctx.ping.mutationKey().at(-1)).toMatchObject({ context: { auth: "alice" } });
    expect(api.ctx.ping.mutationKey().at(-1)).not.toHaveProperty("context.tenant");
    expect(value).not.toHaveBeenCalled();
    await cache.fetchQuery(api.publicInfo.queryOptions());
    await cache.fetchQuery(opts);
    await new MutationObserver(cache, api.ctx.ping.mutationOptions()).mutate();
    expect(requests.map((h) => [h.get("authorization"), h.get("x-tenant-id")])).toEqual([
      [null, null],
      ["secret", "org"],
      ["secret", null],
    ]);
    expect(value).toHaveBeenCalledWith({ signal: expect.any(AbortSignal) });
    // Untyped callers get the same answer at runtime, but never a synchronous throw.
    const options = (unbound.ctx.profile as any).queryOptions();
    expect(options.queryKey.at(-1)).toMatchObject({ unbound: ["auth", "tenant"] });
    await expect(cache.fetchQuery(options)).rejects.toThrow(/"auth" is not bound/);
    cache.clear();
  });

  it("waits while a value is not known and names it in the key", async () => {
    const fetch = vi.fn<FetchLike>(async () => jsonResponse({ type: "ok", data: "done" }));
    const utils = createTanstackQueryUtils(root(fetch));
    const auth = undefined as ContextProvider | undefined;
    const loading = withContext(utils, { auth, tenant: "org" });
    const cache = freshCache();
    const observed = [
      loading.ctx.profile.queryOptions(),
      loading.ctx.feed.queryOptions({ input: { cursor: "a" } }),
      loading.ctx.stream.streamedQueryOptions(),
    ];
    const stops = observed.map((options) => {
      expect(options.queryFn).toBe(skipToken);
      return new QueryObserver(cache, options as any).subscribe(() => {});
    });
    expect(observed[0].queryKey.at(-1)).toEqual({
      type: "query",
      context: { tenant: "org" },
      skipped: true,
      waitingFor: ["auth"],
    });
    const pager = {
      input: (cursor: string | null) => ({ cursor }),
      initialPageParam: null as string | null,
      getNextPageParam: () => undefined,
    };
    const infinite = loading.ctx.feed.infiniteQueryOptions(pager);
    expect(infinite).toMatchObject({ queryFn: skipToken, initialPageParam: null });
    // Different inputs keep different entries, or one would show the other's initial data.
    const seeded = (cursor: string) =>
      loading.ctx.feed.queryOptions({
        input: { cursor },
        initialData: { items: [cursor], nextCursor: null },
      });
    const shown = ["x", "y"].map(
      (cursor) => new QueryObserver(cache, seeded(cursor)).getCurrentResult().data?.items,
    );
    expect(shown).toEqual([["x"], ["y"]]);

    loading.ctx.stream.subscribe({ onError: () => expect.unreachable() }).unsubscribe();
    await expect(
      new MutationObserver(cache, loading.ctx.ping.mutationOptions()).mutate(),
    ).rejects.toMatchObject({ write: "rejected", code: "BadContext", key: "auth" });
    // Public procedures and known keys do not wait.
    await cache.fetchQuery(loading.publicInfo.queryOptions());
    expect(fetch).toHaveBeenCalledOnce();

    // Once the value is known, the same component moves to the real entry.
    const ready = withContext(loading, { auth: identity("alice") }).ctx.profile.queryOptions();
    const observer = new QueryObserver(cache, loading.ctx.profile.queryOptions());
    const stop = observer.subscribe(() => {});
    observer.setOptions(ready);
    await vi.waitFor(() => expect(observer.getCurrentResult().data).toBe("done"));
    stop();
    for (const end of stops) end();
    cache.clear();
  });

  it("scopes path filters to the identity of their view", () => {
    const utils = createTanstackQueryUtils(root(async () => jsonResponse({ type: "ok", data: 1 })));
    const view = (id: string, tenant: string | null | undefined) =>
      withContext(utils, { auth: identity(id), tenant });
    const cache = freshCache();
    for (const id of ["alice", "bob"]) {
      for (const tenant of ["o1", "o2"]) {
        const { profile, feed } = view(id, tenant).ctx;
        cache.setQueryData(profile.queryKey(), `${id}@${tenant}`);
        cache.setQueryData(feed.queryKey({ input: { cursor: null } }), {
          items: [id],
          nextCursor: null,
        });
      }
    }
    cache.setQueryData(utils.publicInfo.queryKey(), "public");
    const matched = (filter: QueryFilters) =>
      cache
        .getQueryCache()
        .findAll(filter)
        .map((q) => {
          const data = q.state.data as string | { items: string[] };
          return typeof data === "string" ? data : `feed:${data.items[0]}`;
        })
        .toSorted();

    expect(matched(utils.pathFilter())).toHaveLength(7);
    const alice = ["alice@o1", "alice@o2", "feed:alice"];
    const session = withContext(utils, { auth: identity("alice") });
    expect(matched(session.ctx.pathFilter())).toEqual(alice);
    expect(matched(session.pathFilter())).toEqual([...alice, "public"]);
    expect(matched(view("alice", "o1").ctx.pathFilter())).toEqual(["alice@o1", "feed:alice"]);
    expect(matched(session.ctx.profile.queryFilter())).toEqual(["alice@o1", "alice@o2"]);
    // An unknown tenant matches no tenant's entries, rather than all of them.
    expect(matched(view("alice", undefined).ctx.pathFilter())).toEqual(["feed:alice"]);
    expect(matched(view("alice", undefined).ctx.profile.queryFilter())).toEqual([]);
    // Other filters still apply, and an own predicate narrows further.
    const none = { predicate: () => false };
    expect(matched(session.pathFilter(none))).toEqual([]);
    expect(matched(session.pathFilter({ stale: true }))).toEqual([]);
    cache.clear();
  });

  it("scopes pending inputs to the context the mutation declares", async () => {
    const response = Promise.withResolvers<Response>();
    const unboundClient = root(() => response.promise);
    const view = (user: string, tenant: string) =>
      createTanstackQueryUtils(withContext(unboundClient, { auth: identity(user), tenant }));
    const client = freshCache();
    const intents = (user: string, tenant: string) => {
      const { filters, select } = pendingMutations({ update: view(user, tenant).ctx.update });
      return client
        .getMutationCache()
        .findAll(filters)
        .map((m) => select(m).input.name);
    };
    const observer = new MutationObserver(client, view("alice", "a").ctx.update.mutationOptions());
    const write = observer.mutate({ name: "private draft" });
    try {
      // `update` declares only `auth`, so another user never sees the draft...
      expect(intents("bob", "a")).toEqual([]);
      expect(intents("alice", "a")).toEqual(["private draft"]);
      // ...and switching the unrelated tenant neither hides nor detaches the write.
      observer.setOptions(view("alice", "b").ctx.update.mutationOptions());
      expect(observer.getCurrentResult().isPending).toBe(true);
      expect(intents("alice", "b")).toEqual(["private draft"]);
    } finally {
      response.resolve(jsonResponse({ type: "ok", data: "done" }));
      await write;
      client.clear();
    }
  });

  it("keeps a bound mutation marker through Vue Query option copying", async () => {
    const client = root(async (_, init) =>
      jsonResponse({
        type: "ok",
        data: new Headers(init?.headers).get("authorization"),
      }),
    );
    const view = withContext(client, { auth: identity("alice") });
    const options = createTanstackQueryUtils(view).ctx.ping.mutationOptions();
    const scope = effectScope();
    const cache = new VueQueryClient();
    try {
      const mutation = scope.run(() => useVueMutation(options, cache))!;
      await expect(mutation.mutateAsync(undefined)).resolves.toBe("alice");
    } finally {
      scope.stop();
      cache.clear();
    }
  });

  it("rejects a marker from another operation on the same view", async () => {
    const fetch = vi.fn();
    const client = root(fetch);
    const api = createTanstackQueryUtils(withContext(client, { auth: identity("alice") }));
    const cache = freshCache();
    const observer = new MutationObserver(cache, {
      ...api.ctx.ping.mutationOptions(),
      mutationKey: api.ctx.update.mutationKey(),
    });
    await expect(observer.mutate()).rejects.toThrow("original rspc client");
    expect(fetch).not.toHaveBeenCalled();
    cache.clear();
  });

  it("isolates concurrent server renders and restores data only for matching public IDs", async () => {
    const client = root(async (_, init) => {
      const user = new Headers(init?.headers).get("authorization")?.split(" ")[1];
      return jsonResponse({ type: "ok", data: user });
    });
    const api = (id: string) =>
      createTanstackQueryUtils(
        withContext(client, {
          auth: identity(id, async () => `secret ${id}`),
          tenant: null,
        }),
      );
    const render = async (id: string) => {
      const cache = freshCache();
      await cache.prefetchQuery(api(id).ctx.profile.queryOptions());
      const payload = JSON.stringify(dehydrate(cache));
      cache.clear();
      expect(payload).not.toContain("secret");
      const browser = freshCache();
      hydrate(browser, JSON.parse(payload));
      expect(browser.getQueryData(api(id).ctx.profile.queryKey())).toBe(id);
      expect(browser.getQueryData(api("other").ctx.profile.queryKey())).toBeUndefined();
      browser.clear();
      return payload;
    };
    const [alice, bob] = await Promise.all([render("alice"), render("bob")]);
    expect(alice).not.toContain("bob");
    expect(bob).not.toContain("alice");
  });

  it("shares sibling write generations and matches inline refresh by canonical public context ID", async () => {
    const writes: { refresh?: unknown; resolve: (r: Response) => void }[] = [];
    const client = root(async (_, init) => {
      if (init?.method !== "POST") return jsonResponse({ type: "ok", data: "refetched" });
      return new Promise<Response>((resolve) =>
        writes.push({ ...JSON.parse(String(init.body)), resolve }),
      );
    }, true);
    const auth = identity("alice");
    const cache = freshCache();
    const policy = { freshness: freshness({ singleFlight: true }) };
    const api = createTanstackQueryUtils(withContext(client, { auth }), policy);
    const input = { cursor: null };
    const query = api.ctx.feed.queryOptions({ input });
    cache.setQueryData(query.queryKey, { items: [], nextCursor: null });
    const stop = new QueryObserver(cache, query).subscribe(() => {});
    const write = (provider = auth) => {
      const sibling = createTanstackQueryUtils(
        withContext(client, { auth: provider, tenant: null }),
        policy,
      );
      return new MutationObserver(cache, sibling.ctx.ping.mutationOptions()).mutate();
    };
    const reply = () =>
      jsonResponse({
        type: "ok",
        data: "saved",
        change: { tags: ["Feed"] },
        refreshed: [{ index: 0, data: "inline", fresh: { etag: "f1", tags: ["Feed"] } }],
      });
    try {
      const pending = write();
      await vi.waitFor(() => expect(writes).toHaveLength(1));
      expect(writes[0]?.refresh).toEqual([{ path: ["ctx", "feed"], input }]);
      writes[0].resolve(reply());
      await pending;
      expect(cache.getQueryData(query.queryKey)).toBe("inline");
      const first = write();
      await vi.waitFor(() => expect(writes).toHaveLength(2));
      expect(writes[1]?.refresh).toBeDefined();
      const second = write();
      await vi.waitFor(() => expect(writes).toHaveLength(3));
      expect(writes[2]?.refresh).toBeUndefined();
      writes[2].resolve(jsonResponse({ type: "ok", data: "saved" }));
      await second;
      writes[1].resolve(reply());
      await first;
      expect(cache.getQueryData(query.queryKey)).toBe("refetched");
      // A recreated provider with the same public ID stays SFM-eligible.
      const recreated = write(identity("alice", () => "alice-v2"));
      await vi.waitFor(() => expect(writes).toHaveLength(4));
      expect(writes[3]?.refresh).toEqual([{ path: ["ctx", "feed"], input }]);
      writes[3].resolve(reply());
      await recreated;
      expect(cache.getQueryData(query.queryKey)).toBe("inline");
      // Distinct public ID (different user or permission scope) is NOT eligible for Alice's query.
      const distinct = write(identity("alice:viewer", () => "viewer"));
      await vi.waitFor(() => expect(writes).toHaveLength(5));
      expect(writes[4]?.refresh).toBeUndefined();
      writes[4].resolve(jsonResponse({ type: "ok", data: "saved" }));
      await distinct;
    } finally {
      stop();
      cache.clear();
    }
  });

  it.each(["alice", "bob"])(
    "resumes paused writes through the issuing provider and rejects restored defaults for %s",
    async (id) => {
      const sent: string[] = [];
      const client = root(async (_, init) => {
        sent.push(new Headers(init?.headers).get("authorization")!);
        return jsonResponse({ type: "ok", data: "saved" });
      });
      const options = (userId: string, token: string) =>
        createTanstackQueryUtils(
          withContext(client, {
            auth: identity(userId, () => token),
          }),
        ).ctx.update.mutationOptions<undefined>();
      const original = options("alice", "original");
      const next = options(id, "replacement");
      const cache = freshCache();
      const restored = freshCache();
      onlineManager.setOnline(false);
      try {
        const observer = new MutationObserver(cache, original);
        const pending = observer.mutate({ name: "private" });
        await vi.waitFor(() => expect(observer.getCurrentResult().isPaused).toBe(true));
        const payload = JSON.stringify(dehydrate(cache));
        expect(payload).not.toContain("original");
        restored.setMutationDefaults([], { mutationFn: next.mutationFn });
        hydrate(restored, JSON.parse(payload));
        observer.setOptions(next);
        // Different IDs detach the observer. Equal IDs replace the function, which still sends
        // through the runtime that issued the write.
        onlineManager.setOnline(true);
        await Promise.all([cache.resumePausedMutations(), restored.resumePausedMutations()]);
        await expect(pending).resolves.toBe("saved");
        expect(restored.getMutationCache().getAll()[0]?.state.error).toMatchObject({
          kind: "transport",
        });
        expect(sent).toEqual(["original"]);
      } finally {
        onlineManager.setOnline(true);
        cache.clear();
        restored.clear();
      }
    },
  );
});

it("shares encoded inputs across keys, dispatch and offers and hydrates checked results", async ({
  onTestFinished,
}) => {
  type Routes = {
    get: Route<"query", string, string>;
    write: Route<"mutation", string, string>;
    events: Route<"subscription", string, string>;
  };
  const id = 9007199254740993n;
  const reads: string[] = [];
  const offers: unknown[] = [];
  const codecs = {
    get: { input: u64, output: u64 },
    write: { input: u64 },
    events: { input: u64, output: u64 },
  };
  const api = createTanstackQueryUtils(
    createClient<Routes, typeof codecs>({
      codecs,
      freshness: { queries: [{ path: ["get"], reads: ["Item"] }] },
      singleFlight: { queries: [["get"]], mutations: [["write"]] },
      transport: httpTransport({
        url: "http://test/rpc",
        subscriptions: subscriptions(),
        async fetch(url, init) {
          if (!init?.body) {
            reads.push(JSON.parse(new URL(url).searchParams.get("input")!));
            return jsonResponse({ type: "ok", data: String(reads.length) });
          }
          const body = JSON.parse(init.body);
          offers.push(body);
          return jsonResponse({
            type: "ok",
            data: "123",
            change: { tags: ["Item"] },
            refreshed: [
              {
                index: 0,
                data: offers.length === 1 ? "123" : "0123",
                fresh: { etag: `e-${offers.length}`, tags: ["Item"] },
              },
            ],
          });
        },
      }),
    }),
    { freshness: freshness({ singleFlight: true }) },
  );
  const cache = new QueryClient();
  const opts = api.get.queryOptions({ input: id, staleTime: Infinity });
  expect(opts.queryKey).toEqual(api.get.queryFilter({ input: id }).queryKey);
  expect(opts.queryKey.at(-1)).toMatchObject({ input: String(id) });
  expect(
    api.get
      .infiniteQueryOptions({
        input: () => id,
        initialPageParam: 0,
        getNextPageParam: () => undefined,
      })
      .queryKey.at(-1),
  ).toMatchObject({ input: String(id) });
  expect(api.events.subscriptionKey({ input: id }).at(-1)).toMatchObject({
    input: String(id),
  });
  expect(api.events.streamedQueryOptions({ input: id }).queryKey).toEqual(
    api.events.streamedQueryKey({ input: id }),
  );
  expect(await cache.fetchQuery(opts)).toBe(1n);
  const stop = new QueryObserver(cache, opts).subscribe(() => {});
  onTestFinished(() => {
    stop();
    cache.clear();
    vi.unstubAllGlobals();
  });
  const write = new MutationObserver(cache, api.write.mutationOptions());
  expect(await write.mutate(id)).toBe("123");
  expect(cache.getQueryData(opts.queryKey)).toBe(123n);
  expect(reads).toEqual([String(id)]);

  const snapshot = dehydrate(cache, {
    serializeData: u64.encode,
    shouldDehydrateMutation: () => false,
  });
  const restored = new QueryClient();
  hydrate(restored, JSON.parse(JSON.stringify(snapshot)), {
    defaultOptions: { deserializeData: u64.decode },
  });
  expect(restored.getQueryData(api.get.queryKey({ input: id }))).toBe(123n);
  restored.clear();

  vi.stubGlobal("reportError", vi.fn());
  expect(await write.mutate(id)).toBe("123");
  expect(cache.getQueryData(opts.queryKey)).toBe(2n);
  expect(reads).toEqual([String(id), String(id)]);
  expect(offers).toEqual([
    {
      input: String(id),
      refresh: [{ path: ["get"], input: String(id) }],
    },
    {
      input: String(id),
      refresh: [{ path: ["get"], input: String(id), etag: "e-1", tags: ["Item"] }],
    },
  ]);
});

describe("mutation settlement: reconnect deadlocks, per-read interruption, and lost-ack recovery", () => {
  const mkQc = (retry: number | false = false, retryDelay?: number) =>
    new QueryClient({
      defaultOptions: {
        queries: {
          staleTime: Infinity,
          retry,
          ...(retryDelay !== undefined ? { retryDelay } : {}),
        },
      },
    });

  it("avoids scoped-mutation reconnect deadlocks when reconciliation GET pauses offline", async () => {
    let value = 0;
    let getAttempts = 0;
    const get1Failed = Promise.withResolvers<void>();
    const api = createTanstackQueryUtils(
      createClient<{ count: Route<"query", null, number>; inc: Route<"mutation", number, number> }>(
        {
          transport: httpTransport({
            url: "http://test/rpc",
            async fetch(url, init) {
              if (url.includes("/count")) {
                if (++getAttempts === 2) {
                  onlineManager.setOnline(false);
                  focusManager.setFocused(false);
                  get1Failed.resolve();
                  throw new TypeError("network down");
                }
                return jsonResponse({ type: "ok", data: value });
              }
              value += JSON.parse(String(init?.body)).input as number;
              return jsonResponse({
                type: "ok",
                data: value,
                change: { tags: ["Count"] },
              });
            },
          }),
        },
      ),
    );
    const qc = mkQc(3, 5);
    const qOpts = api.count.queryOptions();
    const stop = new QueryObserver(qc, qOpts).subscribe(() => {});
    try {
      await qc.fetchQuery(qOpts);
      const mkMut = () =>
        new MutationObserver(qc, { ...api.inc.mutationOptions(), scope: { id: "count" } });
      const p1 = mkMut().mutate(1);
      await get1Failed.promise;
      const p2 = mkMut().mutate(2);
      await new Promise((r) => setTimeout(r, 25));
      onlineManager.setOnline(true);
      focusManager.setFocused(true);
      await qc.resumePausedMutations();
      qc.getQueryCache().onOnline();
      await expect(Promise.all([p1, p2])).resolves.toEqual([1, 3]);
      expect(qc.getQueryData(qOpts.queryKey)).toBe(3);
    } finally {
      onlineManager.setOnline(true);
      focusManager.setFocused(true);
      stop();
      qc.clear();
    }
  });

  it("releases a fast-failing read independently without cutting short a healthy or restarted sibling read", async () => {
    let v = "v1";
    let fastFailed = false;
    let slowCount = 0;
    const slow1 = Promise.withResolvers<Response>();
    const slow2 = Promise.withResolvers<Response>();
    const slow1Started = Promise.withResolvers<void>();
    const api = createTanstackQueryUtils(
      createClient<{
        fast: Route<"query", null, string>;
        slow: Route<"query", null, string>;
        write: Route<"mutation", string, string>;
      }>({
        freshness: {
          queries: [
            { path: ["fast"], reads: ["Fast"] },
            { path: ["slow"], reads: ["Slow"] },
          ],
        },
        transport: httpTransport({
          url: "http://test/rpc",
          async fetch(url, init) {
            if (url.includes("/fast")) {
              if (v !== "v1") {
                fastFailed = true;
                throw new TypeError("fast endpoint failed");
              }
              return jsonResponse({ type: "ok", data: "fast-v1" });
            }
            if (url.includes("/slow")) {
              const n = ++slowCount;
              if (n === 1) return jsonResponse({ type: "ok", data: "slow-v1" });
              if (n === 2) {
                slow1Started.resolve();
                return slow1.promise;
              }
              return slow2.promise;
            }
            const next = JSON.parse(String(init?.body)).input as string;
            v = next;
            if (next === "v2") throw new TypeError("socket dropped after commit");
            return jsonResponse({
              type: "ok",
              data: next,
              change: { tags: ["Slow"] },
            });
          },
        }),
      }),
      { freshness: freshness() },
    );
    const qc = mkQc(2, 5_000);
    const [fastOpts, slowOpts] = [api.fast.queryOptions(), api.slow.queryOptions()];
    const stops = [fastOpts, slowOpts].map((o) => new QueryObserver(qc, o).subscribe(() => {}));
    try {
      await Promise.all([qc.fetchQuery(fastOpts), qc.fetchQuery(slowOpts)]);
      let settled = false;
      const write1 = new MutationObserver(qc, api.write.mutationOptions()).mutate("v2").then(
        () => ((settled = true), undefined),
        (err) => ((settled = true), err),
      );
      await Promise.all([vi.waitFor(() => expect(fastFailed).toBe(true)), slow1Started.promise]);
      await new Promise((r) => setTimeout(r, 25));
      expect(settled).toBe(false);

      // Overlapping write cancels & restarts `slow`; write1 must still wait for the replacement fetch.
      const write2 = new MutationObserver(qc, api.write.mutationOptions()).mutate("v3");
      await vi.waitFor(() => expect(slowCount).toBe(3));
      slow1.resolve(jsonResponse({ type: "ok", data: "slow-v2-stale" }));
      await new Promise((r) => setTimeout(r, 25));
      expect(settled).toBe(false);
      expect(qc.getQueryData(slowOpts.queryKey)).toBe("slow-v1");

      slow2.resolve(jsonResponse({ type: "ok", data: "slow-v3" }));
      expect(await write1).toBeInstanceOf(RspcTransportError);
      await expect(write2).resolves.toBe("v3");
      expect(qc.getQueryData(slowOpts.queryKey)).toBe("slow-v3");
    } finally {
      for (const s of stops) s();
      qc.clear();
    }
  });

  it("settles lost-ack recovery after the first failed GET instead of waiting on query retries", async () => {
    let down = false;
    let gets = 0;
    const api = createTanstackQueryUtils(
      createClient<{ item: Route<"query", null, string>; save: Route<"mutation", string, string> }>(
        {
          transport: httpTransport({
            url: "http://test/rpc",
            async fetch(url) {
              if (url.includes("/item")) {
                gets++;
                if (down) throw new TypeError("still offline");
                return jsonResponse({ type: "ok", data: "initial" });
              }
              down = true;
              throw new TypeError("lost ack");
            },
          }),
        },
      ),
    );
    const qc = mkQc(3, 5_000);
    const qOpts = api.item.queryOptions();
    const stop = new QueryObserver(qc, qOpts).subscribe(() => {});
    try {
      await qc.fetchQuery(qOpts);
      const start = Date.now();
      await expect(
        new MutationObserver(qc, api.save.mutationOptions()).mutate("next"),
      ).rejects.toBeInstanceOf(RspcTransportError);
      expect(Date.now() - start).toBeLessThan(1_000);
      expect(gets).toBe(2);
    } finally {
      stop();
      qc.clear();
    }
  });

  it("recovers context-compatibly on lost ack / 500, sends 0 GETs on domain/middleware/provider/nonInvalidating errors", async () => {
    type AuthProc<K, I, O> = {
      kind: K;
      input: I;
      output: O;
      error: { code: "Invalid" };
      middlewareError: { code: "Denied" };
      context: { auth: "secret" };
    };
    type P = {
      item: AuthProc<"query", null, string>;
      save: AuthProc<"mutation", string, string>;
      ping: AuthProc<"mutation", null, boolean>;
    };
    let mode: "drop" | "500" | "422" | "401" = "drop";
    let failAuth = false;
    let aliceValue = "a1";
    const getLog: string[] = [];
    const root = createClient<P>({
      context: {
        keys: testContext.keys,
        procedures: [
          [["item"], { auth: true }],
          [["save"], { auth: true }],
          [["ping"], { auth: true }],
        ],
      },
      singleFlight: { queries: [], mutations: [], nonInvalidatingMutations: [["ping"]] },
      transport: httpTransport({
        url: "http://test/rpc",
        async fetch(url, init) {
          const who = new Headers(init?.headers).get("authorization") ?? "";
          if (url.includes("/item")) {
            getLog.push(who);
            return jsonResponse({ type: "ok", data: who === "alice" ? aliceValue : "b1" });
          }
          if (mode === "drop") {
            aliceValue = "a2";
            throw new TypeError("socket dropped");
          }
          if (mode === "500") {
            aliceValue = "a3";
            return jsonResponse({ type: "failure", code: "Internal", message: "boom" }, 500);
          }
          return mode === "422"
            ? jsonResponse({ type: "error", error: { code: "Invalid" } }, 422)
            : jsonResponse({ type: "middleware_error", error: { code: "Denied" } }, 401);
        },
      }),
    });
    const aliceView = withContext(root, {
      auth: identity("alice", () => {
        if (failAuth) throw new Error("provider boom");
        return "alice";
      }),
    });
    const bobView = withContext(root, { auth: identity("bob") });
    const [aliceApi, bobApi, otherBaseApi] = [
      createTanstackQueryUtils(aliceView, { freshness: false, baseKey: ["app"] }),
      createTanstackQueryUtils(bobView, { freshness: false, baseKey: ["app"] }),
      createTanstackQueryUtils(aliceView, { freshness: false, baseKey: ["other"] }),
    ];
    const qc = mkQc();
    const [aOpts, bOpts, oOpts] = [aliceApi, bobApi, otherBaseApi].map((a) =>
      a.item.queryOptions(),
    );
    const stops = [aOpts, bOpts, oOpts].map((o) => new QueryObserver(qc, o).subscribe(() => {}));
    try {
      await Promise.all([aOpts, bOpts, oOpts].map((o) => qc.fetchQuery(o)));
      const runSave = () => new MutationObserver(qc, aliceApi.save.mutationOptions()).mutate("x");

      for (const [m, errCls, val] of [
        ["drop", RspcTransportError, "a2"],
        ["500", RspcFrameworkError, "a3"],
      ] as const) {
        getLog.length = 0;
        mode = m;
        await expect(runSave()).rejects.toBeInstanceOf(errCls);
        expect([getLog, qc.getQueryData(aOpts.queryKey), qc.getQueryData(oOpts.queryKey)]).toEqual([
          ["alice"],
          val,
          "a1",
        ]);
      }

      getLog.length = 0;
      mode = "422";
      await expect(runSave()).rejects.toBeInstanceOf(RspcDomainError);
      mode = "401";
      await expect(runSave()).rejects.toBeInstanceOf(RspcMiddlewareError);
      failAuth = true;
      await expect(runSave()).rejects.toBeInstanceOf(RspcTransportError);
      failAuth = false;
      mode = "drop";
      await expect(
        new MutationObserver(qc, aliceApi.ping.mutationOptions()).mutate(),
      ).rejects.toBeInstanceOf(RspcTransportError);
      expect(getLog).toEqual([]);
    } finally {
      for (const stop of stops) stop();
      qc.clear();
    }
  });

  it("waits past Vue Query's nextTick-deferred invalidateQueries for both success and lost-ack recovery", async () => {
    let v = "v1";
    let drop = false;
    let getGate: PromiseWithResolvers<Response> | undefined;
    let getStarted = Promise.withResolvers<void>();
    const api = createTanstackQueryUtils(
      createClient<{ item: Route<"query", null, string>; save: Route<"mutation", string, string> }>(
        {
          transport: httpTransport({
            url: "http://test/rpc",
            async fetch(url, init) {
              if (url.includes("/item")) {
                if (getGate) {
                  const g = getGate;
                  getGate = undefined;
                  getStarted.resolve();
                  return g.promise;
                }
                return jsonResponse({ type: "ok", data: v });
              }
              v = JSON.parse(String(init?.body)).input as string;
              if (drop) throw new TypeError("socket dropped");
              return jsonResponse({ type: "ok", data: v, change: { tags: ["Item"] } });
            },
          }),
        },
      ),
    );
    const vqc = new VueQueryClient({
      defaultOptions: { queries: { retry: 2, retryDelay: 5_000 } },
    });
    const qOpts = api.item.queryOptions();
    const stop = new QueryObserver(vqc, qOpts).subscribe(() => {});
    try {
      await vqc.fetchQuery(qOpts);
      for (const [nextVal, shouldDrop] of [
        ["v2", false],
        ["v3", true],
      ] as const) {
        drop = shouldDrop;
        const gate = Promise.withResolvers<Response>();
        getGate = gate;
        getStarted = Promise.withResolvers<void>();
        let settled = false;
        const p = new MutationObserver(vqc, api.save.mutationOptions()).mutate(nextVal).then(
          (r) => ((settled = true), r),
          (e) => ((settled = true), e),
        );
        await getStarted.promise;
        await new Promise((r) => setTimeout(r, 25));
        expect(settled).toBe(false);
        gate.resolve(jsonResponse({ type: "ok", data: nextVal }));
        const out = await p;
        expect(shouldDrop ? out instanceof RspcTransportError : out === nextVal).toBe(true);
        expect(vqc.getQueryData(qOpts.queryKey)).toBe(nextVal);
      }

      // Vue lost-ack recovery must reject after the first failed GET instead of waiting on retryDelay.
      drop = true;
      const failGate = Promise.withResolvers<Response>();
      getGate = failGate;
      getStarted = Promise.withResolvers<void>();
      const start = Date.now();
      const failing = new MutationObserver(vqc, api.save.mutationOptions()).mutate("v4");
      await getStarted.promise;
      failGate.reject(new TypeError("still offline"));
      await expect(failing).rejects.toBeInstanceOf(RspcTransportError);
      expect(Date.now() - start).toBeLessThan(1_000);
    } finally {
      stop();
      vqc.clear();
    }
  });
});
