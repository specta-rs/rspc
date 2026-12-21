import { types } from "node:util";

import {
  type ContextHeaderValue,
  contextHeader,
  createClient,
  type CursorDescriptor,
  type FetchLike,
  httpTransport,
  isRspcError,
  RspcDomainError,
  RspcError,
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
  hydrate,
  type InfiniteData,
  InfiniteQueryObserver,
  MutationObserver,
  onlineManager,
  QueryClient,
  QueryObserver,
  skipToken,
} from "@tanstack/query-core";
import {
  useInfiniteQuery,
  useMutation,
  useMutationState,
  useSuspenseInfiniteQuery,
} from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, expectTypeOf, it, vi } from "vitest";

import { freshness } from "./freshness";
import {
  createTanstackQueryUtils,
  type Pending,
  pending,
  type TaggedInfiniteQueryKey,
} from "./index";
import { createRspcContext, useSubscription } from "./react";
import { createSubscription } from "./solid";

type AppError = { code: "Boom" };
type ItemPage = { items: string[]; nextCursor: string | null };
type BigPage = { items: string[]; nextCursor: bigint | null };
type NestedPage = {
  items: string[];
  pageInfo: { endCursor: string | null; startCursor: string | null };
};
type CursorQuery<I, O, C extends CursorDescriptor> = {
  kind: "query";
  input: I;
  output: O;
  error: AppError;
  cursor: C;
};
type NullCursor<F extends string = "cursor"> = {
  field: F;
  next: readonly ["nextCursor"];
  initial: "null";
  nextOptional: false;
};

type CursorProcedures = {
  posts: {
    list: CursorQuery<{ limit: number; cursor: string | null }, ItemPage, NullCursor>;
    optCursor: CursorQuery<{ limit: number; cursor?: string | null }, ItemPage, NullCursor>;
    optAll: CursorQuery<{ limit?: number; cursor?: string | null }, ItemPage, NullCursor>;
    cursorOnly: CursorQuery<{ cursor: string | null }, ItemPage, NullCursor>;
    omitInitial: CursorQuery<
      { tag: string; after?: string },
      { items: string[]; next?: string },
      { field: "after"; next: readonly ["next"]; initial: "omit"; nextOptional: true }
    >;
    requiredInitial: CursorQuery<
      { after: string; limit: number },
      ItemPage,
      { field: "after"; next: readonly ["nextCursor"]; initial: "required"; nextOptional: false }
    >;
    falsyNum: CursorQuery<
      { offset: number | null },
      { items: string[]; nextCursor: number | null },
      NullCursor<"offset">
    >;
    falsyStr: CursorQuery<{ token: string | null }, ItemPage, NullCursor<"token">>;
    nestedBiDir: CursorQuery<
      { limit: number; cursor: string | null },
      NestedPage,
      {
        field: "cursor";
        next: readonly ["pageInfo", "endCursor"];
        previous: readonly ["pageInfo", "startCursor"];
        initial: "null";
        nextOptional: false;
      }
    >;
    bigCursor: CursorQuery<{ cursor: string | null }, ItemPage, NullCursor>;
    bump: { kind: "mutation"; input: null; output: boolean; error: AppError };
  };
};

const std = (field = "cursor"): CursorDescriptor => ({
  field,
  next: ["nextCursor"],
  initial: "null",
  nextOptional: false,
});
const CURSORS: readonly (readonly [readonly string[], CursorDescriptor])[] = [
  [["posts", "list"], std()],
  [["posts", "optCursor"], std()],
  [["posts", "optAll"], std()],
  [["posts", "cursorOnly"], std()],
  [
    ["posts", "omitInitial"],
    { field: "after", next: ["next"], initial: "omit", nextOptional: true },
  ],
  [
    ["posts", "requiredInitial"],
    { field: "after", next: ["nextCursor"], initial: "required", nextOptional: false },
  ],
  [["posts", "falsyNum"], std("offset")],
  [["posts", "falsyStr"], std("token")],
  [
    ["posts", "nestedBiDir"],
    {
      field: "cursor",
      next: ["pageInfo", "endCursor"],
      previous: ["pageInfo", "startCursor"],
      initial: "null",
      nextOptional: false,
    },
  ],
  [["posts", "bigCursor"], std()],
];

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
const parseInput = (url: string) =>
  JSON.parse(new URL(url, "http://test").searchParams.get("input")!);
const makeCursorApi = (fetch: FetchLike) =>
  createTanstackQueryUtils(
    createClient<CursorProcedures>({
      cursors: CURSORS,
      transport: httpTransport({ url: "http://test/rpc", fetch }),
    }),
  );

let qc: QueryClient;
beforeEach(() => {
  qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });
});
afterEach(() => qc.clear());

describe("plain tier vs freshness tier wiring guards", () => {
  type PlainProcs = {
    count: { kind: "query"; input: null; output: number; error: AppError };
    secret: { kind: "query"; input: null; output: string; error: AppError };
    bump: { kind: "mutation"; input: null; output: boolean; error: AppError };
  };
  const okFetch: FetchLike = async () => json({ type: "ok", data: 1 });

  it("throws when server declares freshness/singleFlight without freshness() and rejects mixed roots", () => {
    const freshClient = createClient<PlainProcs>({
      features: { freshness: true },
      transport: httpTransport({ url: "http://test/rpc", fetch: okFetch }),
    });
    expect(() => createTanstackQueryUtils(freshClient)).toThrow(/@rspc\/tanstack-query\/freshness/);
    expect(() => createTanstackQueryUtils(freshClient, { freshness: false })).not.toThrow();
    expect(() => createTanstackQueryUtils(freshClient, { freshness: freshness() })).toThrow(
      /mix plain and freshness/,
    );

    const sfmClient = createClient<PlainProcs>({
      singleFlight: { queries: [["count"]], mutations: [["bump"]] },
      transport: httpTransport({ url: "http://test/rpc", fetch: okFetch }),
    });
    expect(() => createTanstackQueryUtils(sfmClient)).toThrow(/@rspc\/tanstack-query\/freshness/);
  });

  it("conservatively invalidates and evicts under baseKey on unexpected change / err.change in freshness: false mode", async () => {
    let mode: "invalidate" | "evict" | "err-evict" = "invalidate";
    const client = createClient<PlainProcs>({
      features: { freshness: true },
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async (url) => {
          if (url.endsWith("/count")) return json({ type: "ok", data: 1 });
          if (url.endsWith("/secret")) return json({ type: "ok", data: "top-secret" });
          if (mode === "invalidate") {
            return json({
              type: "ok",
              data: true,
              change: { scope: "s1", from: "e1:0", rev: "e1:1", tags: ["Count"], evict: [] },
            });
          }
          const evict = { scope: "s1", from: "e1:1", rev: "e1:2", tags: [], evict: ["Secret"] };
          return mode === "evict"
            ? json({ type: "ok", data: true, change: evict })
            : json({ type: "error", error: { code: "Boom" }, change: evict }, 422);
        },
      }),
    });

    const api = createTanstackQueryUtils(client, { freshness: false, baseKey: ["app"] });
    qc.setQueryData(["unrelated"], "untouched");
    await qc.fetchQuery(api.count.queryOptions());
    await qc.fetchQuery(api.secret.queryOptions());
    const mut = new MutationObserver(qc, api.bump.mutationOptions());

    mode = "invalidate";
    await expect(mut.mutate(undefined)).resolves.toBe(true);
    expect([
      qc.getQueryState(api.count.queryKey())?.isInvalidated,
      qc.getQueryState(["unrelated"])?.isInvalidated,
    ]).toEqual([true, false]);

    mode = "evict";
    await expect(mut.mutate(undefined)).resolves.toBe(true);
    expect([qc.getQueryData(api.secret.queryKey()), qc.getQueryData(["unrelated"])]).toEqual([
      undefined,
      "untouched",
    ]);

    await qc.fetchQuery(api.secret.queryOptions());
    mode = "err-evict";
    await expect(mut.mutate(undefined)).rejects.toBeInstanceOf(RspcDomainError);
    expect(qc.getQueryData(api.secret.queryKey())).toBeUndefined();
  });
});

describe("declarative pagination cursors", () => {
  it("infers initialPageParam, getNextPageParam, queryKey, infiniteQueryFilter, and zero-arg cursorOnly", async () => {
    const seen: unknown[] = [];
    const api = makeCursorApi(async (url) => {
      const input = parseInput(url) as { cursor: string | null };
      seen.push(input);
      return json({
        type: "ok",
        data:
          input.cursor === null
            ? { items: ["a", "b"], nextCursor: "p2" }
            : { items: ["c"], nextCursor: null },
      });
    });
    const opts = api.posts.list.infiniteQueryOptions({ input: { limit: 2 } });
    expect(opts.queryKey).toEqual(api.posts.list.infiniteQueryKey({ input: { limit: 2 } }));

    const data = await qc.fetchInfiniteQuery({ ...opts, pages: 3 });
    expect([data.pages, data.pageParams, seen]).toEqual([
      [
        { items: ["a", "b"], nextCursor: "p2" },
        { items: ["c"], nextCursor: null },
      ],
      [null, "p2"],
      [
        { limit: 2, cursor: null },
        { limit: 2, cursor: "p2" },
      ],
    ]);

    await qc.invalidateQueries(api.posts.list.infiniteQueryFilter({ input: { limit: 2 } }));
    expect(qc.getQueryState(opts.queryKey)?.isInvalidated).toBe(true);

    const zeroOpts = api.posts.cursorOnly.infiniteQueryOptions();
    expect(zeroOpts.queryKey).toEqual(api.posts.cursorOnly.infiniteQueryKey());
    expect((await qc.fetchInfiniteQuery(zeroOpts)).pages[0]?.items).toEqual(["a", "b"]);
  });

  it("handles initial: 'omit', initial: 'required', and falsy cursors (0 and '')", async () => {
    const seen: Record<string, unknown[]> = { omit: [], req: [], num: [], str: [] };
    const api = makeCursorApi(async (url) => {
      const input = parseInput(url) as Record<string, unknown>;
      if (url.includes("omitInitial")) {
        seen.omit.push(input);
        return json({
          type: "ok",
          data: "after" in input ? { items: ["p2"] } : { items: ["p1"], next: "c1" },
        });
      }
      if (url.includes("requiredInitial")) {
        seen.req.push(input);
        return json({
          type: "ok",
          data:
            input.after === "start"
              ? { items: ["r1"], nextCursor: "r2" }
              : { items: ["r2"], nextCursor: null },
        });
      }
      if (url.includes("falsyNum")) {
        seen.num.push(input.offset);
        return json({
          type: "ok",
          data:
            input.offset === null
              ? { items: ["first"], nextCursor: 0 }
              : { items: ["zero"], nextCursor: null },
        });
      }
      seen.str.push(input.token);
      return json({
        type: "ok",
        data:
          input.token === null
            ? { items: ["first"], nextCursor: "" }
            : { items: ["empty"], nextCursor: null },
      });
    });

    const omit = await qc.fetchInfiniteQuery({
      ...api.posts.omitInitial.infiniteQueryOptions({ input: { tag: "rust" } }),
      pages: 3,
    });
    expect([omit.pages, seen.omit, "after" in (seen.omit[0] as object)]).toEqual([
      [{ items: ["p1"], next: "c1" }, { items: ["p2"] }],
      [{ tag: "rust" }, { tag: "rust", after: "c1" }],
      false,
    ]);

    const req = await qc.fetchInfiniteQuery({
      ...api.posts.requiredInitial.infiniteQueryOptions({
        input: { limit: 10 },
        initialPageParam: "start",
      }),
      pages: 3,
    });
    expect([req.pages.map((p) => p.items), seen.req]).toEqual([
      [["r1"], ["r2"]],
      [
        { limit: 10, after: "start" },
        { limit: 10, after: "r2" },
      ],
    ]);

    const num = await qc.fetchInfiniteQuery({
      ...api.posts.falsyNum.infiniteQueryOptions(),
      pages: 3,
    });
    expect([num.pages.map((p) => p.items), num.pageParams, seen.num]).toEqual([
      [["first"], ["zero"]],
      [null, 0],
      [null, 0],
    ]);

    const str = await qc.fetchInfiniteQuery({
      ...api.posts.falsyStr.infiniteQueryOptions(),
      pages: 3,
    });
    expect([str.pages.map((p) => p.items), str.pageParams, seen.str]).toEqual([
      [["first"], ["empty"]],
      [null, ""],
      [null, ""],
    ]);
  });

  it("supports nested cursor paths and bidirectional previous cursors", async () => {
    const api = makeCursorApi(async (url) => {
      const { cursor } = parseInput(url) as { cursor: string | null };
      const data =
        cursor === null
          ? { items: ["m1"], pageInfo: { startCursor: "prev-0", endCursor: "next-2" } }
          : cursor === "next-2"
            ? { items: ["m2"], pageInfo: { startCursor: "prev-1", endCursor: null } }
            : { items: ["m0"], pageInfo: { startCursor: null, endCursor: "next-1" } };
      return json({ type: "ok", data });
    });
    const obs = new InfiniteQueryObserver(
      qc,
      api.posts.nestedBiDir.infiniteQueryOptions({ input: { limit: 1 } }),
    );
    const stop = obs.subscribe(() => {});
    try {
      await vi.waitFor(() => expect(obs.getCurrentResult().data?.pages).toHaveLength(1));
      await obs.fetchNextPage();
      await obs.fetchPreviousPage();
      expect(obs.getCurrentResult().data?.pages.map((p) => p.items)).toEqual([
        ["m0"],
        ["m1"],
        ["m2"],
      ]);
      expect(obs.getCurrentResult().data?.pageParams).toEqual(["prev-0", null, "next-2"]);
    } finally {
      stop();
    }
  });

  it("encodes bigint cursors via codec, keeping pageParams JSON-safe through dehydrate/hydrate", async () => {
    const seenWire: unknown[] = [];
    const optU64 = {
      encode: (v: bigint | null) => (v === null ? null : u64.encode(v)),
      decode: (v: string | null) => (v === null ? null : u64.decode(v)),
    };
    const codecs = {
      posts: {
        bigCursor: {
          input: {
            encode: (v: { cursor: bigint | null }) => ({ cursor: optU64.encode(v.cursor) }),
            decode: (v: { cursor: string | null }) => ({ cursor: optU64.decode(v.cursor) }),
          },
          output: {
            encode: (v: BigPage) => ({ items: v.items, nextCursor: optU64.encode(v.nextCursor) }),
            decode: (v: ItemPage) => ({ items: v.items, nextCursor: optU64.decode(v.nextCursor) }),
          },
        },
      },
    };
    const api = createTanstackQueryUtils(
      createClient<CursorProcedures, typeof codecs>({
        codecs,
        cursors: CURSORS,
        transport: httpTransport({
          url: "http://test/rpc",
          fetch: async (url) => {
            const { cursor } = parseInput(url) as { cursor: string | null };
            seenWire.push(cursor);
            return json({
              type: "ok",
              data:
                cursor === null
                  ? { items: ["first"], nextCursor: "9007199254740993" }
                  : { items: ["second"], nextCursor: null },
            });
          },
        }),
      }),
    );
    const opts = api.posts.bigCursor.infiniteQueryOptions({ cursor: u64 });
    const data = await qc.fetchInfiniteQuery({ ...opts, pages: 3 });
    expect([data.pages, data.pageParams, seenWire]).toEqual([
      [
        { items: ["first"], nextCursor: 9007199254740993n },
        { items: ["second"], nextCursor: null },
      ],
      [null, "9007199254740993"],
      [null, "9007199254740993"],
    ]);

    const snapshot = JSON.stringify(
      dehydrate(qc, {
        serializeData: (d) =>
          d && typeof d === "object" && "pages" in d
            ? {
                ...(d as InfiniteData<BigPage, string | null>),
                pages: (d as InfiniteData<BigPage, string | null>).pages.map((p) => ({
                  items: p.items,
                  nextCursor: p.nextCursor?.toString() ?? null,
                })),
              }
            : d,
      }),
    );
    const restored = new QueryClient();
    hydrate(restored, JSON.parse(snapshot));
    expect(
      restored.getQueryData<InfiniteData<unknown, string | null>>(opts.queryKey)?.pageParams,
    ).toEqual([null, "9007199254740993"]);
    restored.clear();
  });

  it("disables infinite SFM offers when caller overrides getNextPageParam", async () => {
    const refreshOffers: unknown[] = [];
    const api = createTanstackQueryUtils(
      createClient<CursorProcedures>({
        cursors: CURSORS,
        features: { freshness: true },
        singleFlight: { queries: [["posts", "list"]], mutations: [["posts", "bump"]] },
        freshness: { queries: [{ path: ["posts", "list"], reads: ["Posts"], paginated: true }] },
        transport: httpTransport({
          url: "http://test/rpc",
          fetch: async (url, init) => {
            if (url.includes("/posts.bump")) {
              refreshOffers.push(JSON.parse(String(init?.body)).refresh);
              return json({
                type: "ok",
                data: true,
                change: { scope: "s1", from: "e1:0", rev: "e1:1", tags: ["Posts"], evict: [] },
              });
            }
            return json({
              type: "ok",
              data: { items: ["a"], nextCursor: "p2" },
              fresh: { scope: "s1", rev: "e1:0", tags: ["Posts"], etag: "et-0" },
            });
          },
        }),
      }),
      { freshness: freshness({ singleFlight: true }) },
    );
    const obs = new InfiniteQueryObserver(
      qc,
      api.posts.list.infiniteQueryOptions({
        input: { limit: 1 },
        getNextPageParam: () => "custom",
      }),
    );
    const stop = obs.subscribe(() => {});
    try {
      await vi.waitFor(() => expect(obs.getCurrentResult().data?.pages).toHaveLength(1));
      await new MutationObserver(qc, api.posts.bump.mutationOptions()).mutate();
      expect(refreshOffers).toEqual([undefined]);
    } finally {
      stop();
    }
  });
});

function useCursorTypeChecks(
  api: ReturnType<typeof createTanstackQueryUtils<CursorProcedures>>,
  bigApi: ReturnType<
    typeof createTanstackQueryUtils<{
      posts: { bigCursor: CursorQuery<{ cursor: bigint | null }, BigPage, NullCursor> };
    }>
  >,
  maybeLimit: number | undefined,
) {
  const iq = useInfiniteQuery(api.posts.list.infiniteQueryOptions({ input: { limit: 10 } }));
  expectTypeOf(iq.data).toEqualTypeOf<InfiniteData<ItemPage, string | null> | undefined>();
  expectTypeOf(iq.error).toEqualTypeOf<RspcError<AppError> | null>();

  const siq = useSuspenseInfiniteQuery(
    api.posts.list.infiniteQueryOptions({ input: { limit: 10 } }),
  );
  expectTypeOf(siq.data).toEqualTypeOf<InfiniteData<ItemPage, string | null>>();

  const zero = useInfiniteQuery(api.posts.cursorOnly.infiniteQueryOptions());
  expectTypeOf(zero.data).toEqualTypeOf<InfiniteData<ItemPage, string | null> | undefined>();

  const skipped = useInfiniteQuery(
    api.posts.list.infiniteQueryOptions(
      maybeLimit !== undefined ? { input: { limit: maybeLimit } } : skipToken,
    ),
  );
  expectTypeOf(skipped.data).toEqualTypeOf<InfiniteData<ItemPage, string | null> | undefined>();
  // @ts-expect-error skipToken is disallowed in useSuspenseInfiniteQuery
  useSuspenseInfiniteQuery(api.posts.list.infiniteQueryOptions(skipToken));

  api.posts.requiredInitial.infiniteQueryOptions({
    input: { limit: 10 },
    initialPageParam: "start",
  });
  // @ts-expect-error initialPageParam is required when cursor.initial === "required"
  api.posts.requiredInitial.infiniteQueryOptions({ input: { limit: 10 } });

  const bigOk = useInfiniteQuery(bigApi.posts.bigCursor.infiniteQueryOptions({ cursor: u64 }));
  expectTypeOf(bigOk.data).toEqualTypeOf<InfiniteData<BigPage, string | null> | undefined>();
  // @ts-expect-error bigint cursor requires a WireCodec (`cursor: u64`)
  bigApi.posts.bigCursor.infiniteQueryOptions();

  // Declarative infiniteQueryKey() stays DataTag-branded (optional & required cursors).
  type ListKey = TaggedInfiniteQueryKey<ItemPage, string | null, RspcError<AppError>>;
  type OmitKey = TaggedInfiniteQueryKey<
    { items: string[]; next?: string },
    string | null,
    RspcError<AppError>
  >;
  type RequiredKey = TaggedInfiniteQueryKey<ItemPage, string, RspcError<AppError>>;
  const optCursorKey = api.posts.optCursor.infiniteQueryKey({ input: { limit: 10 } });
  expectTypeOf(optCursorKey).toEqualTypeOf<ListKey>();
  expectTypeOf(api.posts.list.infiniteQueryKey({ input: { limit: 10 } })).toEqualTypeOf<ListKey>();
  expectTypeOf(api.posts.optAll.infiniteQueryKey()).toEqualTypeOf<ListKey>();
  expectTypeOf(api.posts.optAll.infiniteQueryKey({ input: { limit: 5 } })).toEqualTypeOf<ListKey>();
  expectTypeOf(api.posts.cursorOnly.infiniteQueryKey()).toEqualTypeOf<ListKey>();
  expectTypeOf(bigApi.posts.bigCursor.infiniteQueryKey({ cursor: u64 })).toEqualTypeOf<
    TaggedInfiniteQueryKey<BigPage, string | null, RspcError<AppError>>
  >();
  expectTypeOf(
    api.posts.omitInitial.infiniteQueryKey({ input: { tag: "rust" } }),
  ).toEqualTypeOf<OmitKey>();
  expectTypeOf(
    api.posts.requiredInitial.infiniteQueryKey({ input: { limit: 10 }, initialPageParam: "start" }),
  ).toEqualTypeOf<RequiredKey>();
  // Partial keys (missing exact declarative arguments) stay unbranded.
  expectTypeOf(api.posts.requiredInitial.infiniteQueryKey({ input: { limit: 10 } })).toEqualTypeOf<
    readonly unknown[]
  >();
  expectTypeOf(api.posts.list.infiniteQueryKey()).toEqualTypeOf<readonly unknown[]>();

  // ReturnType<typeof ...infiniteQueryKey> stays branded for declarative cursor procedures.
  expectTypeOf<ReturnType<typeof api.posts.list.infiniteQueryKey>>().toEqualTypeOf<ListKey>();
  expectTypeOf<ReturnType<typeof api.posts.optCursor.infiniteQueryKey>>().toEqualTypeOf<ListKey>();
  expectTypeOf<ReturnType<typeof api.posts.cursorOnly.infiniteQueryKey>>().toEqualTypeOf<ListKey>();
  expectTypeOf<
    ReturnType<typeof api.posts.omitInitial.infiniteQueryKey>
  >().toEqualTypeOf<OmitKey>();
  expectTypeOf<
    ReturnType<typeof api.posts.requiredInitial.infiniteQueryKey>
  >().toEqualTypeOf<RequiredKey>();

  // setQueryData / getQueryData infer InfiniteData cleanly without TS2322.
  qc.setQueryData(optCursorKey, (old) => {
    expectTypeOf(old).toEqualTypeOf<InfiniteData<ItemPage, string | null> | undefined>();
    return old;
  });
  expectTypeOf(qc.getQueryData(optCursorKey)).toEqualTypeOf<
    InfiniteData<ItemPage, string | null> | undefined
  >();
}

describe("declarative pagination cursor type checks", () => {
  it("enforces cursor inference, branded infiniteQueryKey with setQueryData, required initialPageParam, and non-JSON codec requirements", async () => {
    expect(typeof useCursorTypeChecks).toBe("function");
    // Runtime verification that optional-cursor infiniteQueryKey matches infiniteQueryOptions and setQueryData works.
    const api = makeCursorApi(async () =>
      json({ type: "ok", data: { items: ["a"], nextCursor: "p2" } }),
    );
    const opts = api.posts.optCursor.infiniteQueryOptions({ input: { limit: 10 } });
    const key = api.posts.optCursor.infiniteQueryKey({ input: { limit: 10 } });
    expect(key).toEqual(opts.queryKey);
    await qc.fetchInfiniteQuery(opts);
    qc.setQueryData(key, (old) =>
      old
        ? { ...old, pages: old.pages.map((p) => ({ ...p, items: [...p.items, "b"] })) }
        : undefined,
    );
    expect(qc.getQueryData(key)?.pages[0]?.items).toEqual(["a", "b"]);
  });
});

describe("pending() optimistic mutation selector", () => {
  type OptAuthProc<K, I, O> = {
    kind: K;
    input: I;
    output: O;
    error: AppError;
    context: { auth: ContextHeaderValue<"auth"> | null };
  };
  type PendingProcs = {
    todos: {
      list: OptAuthProc<"query", null, string[]>;
      add: OptAuthProc<"mutation", { title: string }, { id: number }>;
      clear: OptAuthProc<"mutation", null, boolean>;
    };
  };

  const selectPending = <T extends Record<string, any>>(
    client: QueryClient,
    spec: ReturnType<typeof pending<T>>,
  ) => client.getMutationCache().findAll(spec.filters).map(spec.select);

  it("discriminates concurrent/identical inputs with seq & paused, survives view/client/token churn, and rejects foreign/forged/bigint keys", async () => {
    const gates: Array<PromiseWithResolvers<Response>> = [];
    let closed = false;
    const makeClient = () =>
      createClient<PendingProcs>({
        contextHeaders: { auth: "authorization" },
        procedureContext: ["list", "add", "clear"].map((k) => [["todos", k], [["auth", false]]]),
        transport: httpTransport({
          url: "http://test/rpc",
          fetch: async () => {
            if (closed) return json({ type: "ok", data: { id: 1 } });
            const g = Promise.withResolvers<Response>();
            gates.push(g);
            return g.promise;
          },
        }),
      });
    const [root1, root2] = [makeClient(), makeClient()];
    const view = (root: ReturnType<typeof makeClient>, id: string | null, tok?: string) =>
      createTanstackQueryUtils(
        withContext(root, {
          auth: id === null ? null : contextHeader("auth", { id, value: () => tok ?? id }),
        }),
      );
    const [alice1, aliceRotated, aliceNewClient, bob, anon] = [
      view(root1, "alice", "tok-1"),
      view(root1, "alice", "tok-2"),
      view(root2, "alice", "tok-3"),
      view(root1, "bob"),
      view(root1, null),
    ];

    expect(() => pending({ a: alice1.todos.add, b: alice1.todos.add })).toThrow(TypeError);

    const forgedGate = Promise.withResolvers<unknown>();
    const bigintGate = Promise.withResolvers<unknown>();
    const inflight = [
      new MutationObserver(
        qc,
        alice1.todos.add.mutationOptions({ rspc: { headers: { "Idempotency-Key": "k1" } } }),
      ).mutate({ input: { title: "milk" } }),
      new MutationObserver(qc, alice1.todos.add.mutationOptions()).mutate({
        input: { title: "milk" },
      }),
      new MutationObserver(qc, alice1.todos.clear.mutationOptions()).mutate(),
      new MutationObserver(qc, bob.todos.add.mutationOptions()).mutate({
        input: { title: "bob-only" },
      }),
      new MutationObserver(qc, alice1.todos.add.mutationOptions()).mutate({
        input: { title: "per-call-override" },
        context: { auth: contextHeader("auth", "bob") },
      }),
      new MutationObserver(qc, anon.todos.add.mutationOptions()).mutate({
        input: { title: "anon-only" },
      }),
      new MutationObserver(qc, {
        mutationKey: alice1.todos.add.mutationKey(),
        mutationFn: () => forgedGate.promise,
      }).mutate({ input: { title: "forged" } } as never),
      (() => {
        const addOpts = alice1.todos.add.mutationOptions();
        const splicedKey = [
          ...alice1.todos.clear.mutationKey().slice(0, -1),
          addOpts.mutationKey.at(-1),
        ];
        return new MutationObserver(qc, {
          mutationKey: splicedKey,
          mutationFn: addOpts.mutationFn,
        }).mutate({ input: { title: "spliced" } });
      })(),
      (() => {
        const addOpts = alice1.todos.add.mutationOptions();
        return new MutationObserver(qc, {
          mutationKey: [1n, ...addOpts.mutationKey],
          mutationFn: addOpts.mutationFn,
        }).mutate({ input: { title: "bigint-spliced" } });
      })(),
      new MutationObserver(qc, {
        mutationKey: ["foreign", 42n],
        mutationFn: () => bigintGate.promise,
      }).mutate(),
    ];

    onlineManager.setOnline(false);
    let pPaused!: Promise<unknown>;
    try {
      pPaused = new MutationObserver(qc, alice1.todos.add.mutationOptions()).mutate({
        input: { title: "offline" },
      });
      const sel1 = pending({ add: alice1.todos.add, clear: alice1.todos.clear });
      const items = selectPending(qc, sel1);
      expect(items.map(({ kind, input, paused }) => ({ kind, input, paused }))).toEqual([
        { kind: "add", input: { title: "milk" }, paused: false },
        { kind: "add", input: { title: "milk" }, paused: false },
        { kind: "clear", input: undefined, paused: false },
        { kind: "add", input: { title: "offline" }, paused: true },
      ]);
      expect(items[0].seq).toBeLessThan(items[1].seq);
      expect(
        selectPending(
          qc,
          pending({ add: aliceRotated.todos.add, clear: aliceRotated.todos.clear }),
        ),
      ).toEqual(items);
      expect(
        selectPending(
          qc,
          pending({ add: aliceNewClient.todos.add, clear: aliceNewClient.todos.clear }),
        ),
      ).toEqual(items);
      expect(selectPending(qc, pending({ add: bob.todos.add })).map((x) => x.input)).toEqual([
        { title: "bob-only" },
      ]);
      expect(selectPending(qc, pending({ add: anon.todos.add })).map((x) => x.input)).toEqual([
        { title: "anon-only" },
      ]);

      // JSON-hydrated mutation loses ownership proof.
      const snap = JSON.parse(
        JSON.stringify(
          dehydrate(qc, {
            shouldDehydrateQuery: () => false,
            shouldDehydrateMutation: (m) => m.options.mutationKey?.[0] === "rspc",
          }),
        ),
      );
      const restored = new QueryClient();
      hydrate(restored, snap);
      expect(selectPending(restored, sel1)).toEqual([]);
      restored.clear();
    } finally {
      closed = true;
      onlineManager.setOnline(true);
      pPaused?.catch(() => {});
      for (const g of gates) g.resolve(json({ type: "ok", data: { id: 1 } }));
      forgedGate.resolve(null);
      bigintGate.resolve(null);
      qc.clear();
      await Promise.allSettled(inflight);
    }
    expect(selectPending(qc, pending({ add: alice1.todos.add }))).toEqual([]);
  });

  it("narrows Pending<T> by kind and rejects query procedures at compile time", () => {
    function usePendingTypeCheck(api: ReturnType<typeof createTanstackQueryUtils<PendingProcs>>) {
      const family = { add: api.todos.add, clear: api.todos.clear };
      const items = useMutationState(pending(family));
      expectTypeOf(items).toEqualTypeOf<Pending<typeof family>[]>();
      for (const item of items) {
        if (item.kind === "add") {
          expectTypeOf(item.input).toEqualTypeOf<{ title: string }>();
        } else {
          expectTypeOf(item.kind).toEqualTypeOf<"clear">();
          expectTypeOf(item.input).toEqualTypeOf<null | undefined>();
        }
        expectTypeOf(item.seq).toEqualTypeOf<number>();
        expectTypeOf(item.paused).toEqualTypeOf<boolean>();
      }
      // @ts-expect-error query procedures are not valid in pending()
      pending({ list: api.todos.list });
    }
    expect(typeof usePendingTypeCheck).toBe("function");
  });
});

describe("mutationOptions() — RspcMutationError write certainty + freshness/SFM + lost-ack recovery", () => {
  type PaymentError = { code: "CardDeclined"; reason: string };
  type AuthMwError = { code: "Unauthorized" };
  type CaptureResult = { txId: string; status: "captured" };
  type AuthContext = { auth: ContextHeaderValue<"auth"> };
  type AuthQuery<O> = { kind: "query"; input: null; output: O; error: never; context: AuthContext };
  type PaymentProcs = {
    payments: {
      balance: AuthQuery<{ cents: number }>;
      receipts: AuthQuery<string[]>;
      secretToken: AuthQuery<string>;
      capture: {
        kind: "mutation";
        input: { amountCents: number; idempotencyKey: string };
        output: CaptureResult;
        error: PaymentError;
        middlewareError: AuthMwError;
        context: AuthContext;
      };
    };
  };
  const authRequired = (...names: string[]) =>
    names.map((name) => [["payments", name], [["auth", true]]] as const);
  const change = (from: number, tags: string[], evict: string[] = []) => ({
    scope: "u1",
    from: `e1:${from}`,
    rev: `e1:${from + 1}`,
    tags,
    evict,
  });

  const catchMutationError = async (
    promise: Promise<unknown>,
  ): Promise<RspcMutationError<PaymentError, AuthMwError>> => {
    try {
      await promise;
    } catch (err) {
      return err as RspcMutationError<PaymentError, AuthMwError>;
    }
    throw new Error("Expected mutation to reject");
  };

  it("stamps err.write on rejected/unknown failures, reconciles SFM/eviction/lost-ack, and integrates with TanStack retry & JSON.stringify (freshness mode)", async () => {
    let balance = 1000;
    let receipts = ["tx-0"];
    let serverRev = 3;
    let failAuthProvider: Error | false = false;
    let failTransportHeaders = false;
    const authBoom = new Error("clerk session expired");
    const headersBoom = new Error("headers provider failed");
    const frozenShared = Object.freeze(new RspcTransportError("shared frozen failure"));
    const getLog: string[] = [];
    const postBodies: unknown[] = [];
    const reads = {
      balance: () => ({ data: { cents: balance }, tag: "Payments/Balance", etag: `b-${balance}` }),
      receipts: () => ({ data: receipts, tag: "Payments/Receipts", etag: `r-${receipts.length}` }),
      secretToken: () => ({ data: "one-time-token", tag: "Payments/Secret", etag: "s-1" }),
    };
    let retryOnceAttempts = 0;
    // Each capture failure mode moves the server state the way that failure would.
    const captures = {
      "reject-503": () => json({ type: "failure", code: "Unavailable", message: "busy" }, 503),
      "retry-503-then-ok": () => {
        retryOnceAttempts++;
        if (retryOnceAttempts === 1) {
          return json({ type: "failure", code: "Unavailable", message: "try again" }, 503);
        }
        return json({ type: "ok", data: { txId: "tx-retry", status: "captured" } });
      },
      "unknown-422": () =>
        json({ type: "error", error: { code: "CardDeclined", reason: "insufficient_funds" } }, 422),
      "unknown-401": () => json({ type: "middleware_error", error: { code: "Unauthorized" } }, 401),
      "unknown-422-change": () => {
        [balance, serverRev] = [600, 5];
        const error = { code: "CardDeclined", reason: "post_commit_audit_fail" };
        return json({ type: "error", error, change: change(4, ["Payments/Balance"]) }, 422);
      },
      "unknown-drop": () => {
        [balance, serverRev] = [500, 6];
        throw new TypeError("socket closed");
      },
      "unknown-frozen": () => {
        throw frozenShared;
      },
      "unknown-500": () => {
        [balance, serverRev] = [400, 7];
        return json({ type: "failure", code: "Internal", message: "boom" }, 500);
      },
    };
    let mode: keyof typeof captures = "reject-503";
    let captureGate: PromiseWithResolvers<Response> | undefined;

    const root = createClient<PaymentProcs>({
      contextHeaders: { auth: "authorization" },
      procedureContext: authRequired("balance", "receipts", "secretToken", "capture"),
      features: { freshness: true },
      freshness: {
        queries: Object.entries(reads).map(([name, read]) => ({
          path: ["payments", name],
          reads: [read().tag],
        })),
      },
      singleFlight: { queries: [["payments", "balance"]], mutations: [["payments", "capture"]] },
      transport: httpTransport({
        url: "http://test/rpc",
        headers: () => {
          if (failTransportHeaders) throw headersBoom;
          return {};
        },
        fetch: async (url, init) => {
          for (const [name, read] of Object.entries(reads)) {
            if (!url.includes(`/payments.${name}`)) continue;
            getLog.push(name);
            const { data, tag, etag } = read();
            const fresh = { scope: "u1", rev: `e1:${serverRev}`, tags: [tag], etag };
            return json({ type: "ok", data, fresh });
          }
          postBodies.push(JSON.parse(String(init?.body)));
          const gate = captureGate;
          captureGate = undefined;
          return gate ? gate.promise : captures[mode]();
        },
      }),
    });

    const view = withContext(root, {
      auth: contextHeader("auth", {
        id: "alice",
        value: () => {
          if (failAuthProvider) throw failAuthProvider;
          return "Bearer alice";
        },
      }),
    });
    const api = createTanstackQueryUtils(view, {
      freshness: freshness({ singleFlight: true }),
    });

    const bOpts = api.payments.balance.queryOptions();
    const rOpts = api.payments.receipts.queryOptions();
    const sOpts = api.payments.secretToken.queryOptions();
    const stops = [
      new QueryObserver(qc, bOpts).subscribe(() => {}),
      new QueryObserver(qc, rOpts).subscribe(() => {}),
    ];
    try {
      await Promise.all([qc.fetchQuery(bOpts), qc.fetchQuery(rOpts), qc.fetchQuery(sOpts)]);
      getLog.length = 0;

      const selectPending = () => {
        const spec = pending({ capture: api.payments.capture });
        return qc.getMutationCache().findAll(spec.filters).map(spec.select);
      };
      const seenErrors: RspcMutationError<PaymentError, AuthMwError>[] = [];
      const mut = new MutationObserver(
        qc,
        api.payments.capture.mutationOptions({
          onError: (err) => {
            seenErrors.push(err);
          },
        }),
      );
      let seq = 0;
      const captureFail = async (
        next: typeof mode,
        write: "rejected" | "unknown",
        ctor: abstract new (...args: never[]) => unknown,
      ) => {
        mode = next;
        const err = await catchMutationError(
          mut.mutate({ input: { amountCents: 100, idempotencyKey: `k${++seq}` } }),
        );
        expect(err.write).toBe(write);
        expect(err).toBeInstanceOf(ctor);
        expect(err).toBeInstanceOf(RspcError);
        expect(err).toBeInstanceOf(Error);
        expect(isRspcError(err)).toBe(true);
        expect(types.isNativeError(err)).toBe(true);
        if (typeof Error.isError === "function") expect(Error.isError(err)).toBe(true);
        expect(mut.getCurrentResult().isError).toBe(true);
        expect(seenErrors.at(-1)).toBe(err);
        expect(JSON.parse(JSON.stringify(err))).toMatchObject({ write });
        return err;
      };

      // 1. Acknowledged: 1-RTT SFM updates balance without GET, invalidates/refetches receipts, evicts inactive secretToken, and clears pending() after settlement.
      const gate = Promise.withResolvers<Response>();
      captureGate = gate;
      const inflight = mut.mutate({ input: { amountCents: 300, idempotencyKey: "k0" } });
      await vi.waitFor(() => expect(postBodies).toHaveLength(1));
      expect(selectPending()).toHaveLength(1);
      expect(selectPending()[0]).toMatchObject({
        kind: "capture",
        input: { amountCents: 300, idempotencyKey: "k0" },
      });
      expect(postBodies[0]).toMatchObject({
        refresh: [expect.objectContaining({ path: ["payments", "balance"] })],
      });
      [balance, receipts, serverRev] = [700, ["tx-0", "tx-1"], 4];
      const fresh = { scope: "u1", rev: "e1:4", tags: ["Payments/Balance"], etag: "b-700" };
      gate.resolve(
        json({
          type: "ok",
          data: { txId: "tx-1", status: "captured" },
          change: change(3, ["Payments/Balance", "Payments/Receipts"], ["Payments/Secret"]),
          refreshed: [{ index: 0, data: { cents: 700 }, fresh }],
        }),
      );
      expect(await inflight).toEqual({ txId: "tx-1", status: "captured" });
      expect(mut.getCurrentResult().isSuccess).toBe(true);
      expect(selectPending()).toEqual([]);
      // Balance updated inline (NO GET!), receipts refetched via tag invalidation, secretToken evicted!
      expect(getLog).toEqual(["receipts"]);
      expect(qc.getQueryData(bOpts.queryKey)).toEqual({ cents: 700 });
      expect(qc.getQueryData(rOpts.queryKey)).toEqual(["tx-0", "tx-1"]);
      expect(qc.getQueryData(sOpts.queryKey)).toBeUndefined();

      // 2. Rejected: 503 admission, context provider throw, transport headers throw, missing context, wrong owner — zero refetches, err.write === "rejected".
      getLog.length = 0;
      expect(await captureFail("reject-503", "rejected", RspcFrameworkError)).toMatchObject({
        code: "Unavailable",
        status: 503,
      });

      failAuthProvider = authBoom;
      expect(await captureFail("reject-503", "rejected", RspcTransportError)).toMatchObject({
        kind: "transport",
        cause: authBoom,
      });
      failAuthProvider = false;

      failTransportHeaders = true;
      expect(await captureFail("reject-503", "rejected", RspcTransportError)).toMatchObject({
        kind: "transport",
        cause: headersBoom,
      });
      failTransportHeaders = false;

      const unboundApi = createTanstackQueryUtils(root, {
        freshness: freshness({ singleFlight: true }),
      });
      const rLocal = await catchMutationError(
        new MutationObserver(qc, unboundApi.payments.capture.mutationOptions()).mutate({
          input: { amountCents: 100, idempotencyKey: "k5" },
        } as never),
      );
      expect(rLocal).toMatchObject({ write: "rejected", kind: "transport" });
      expect(rLocal.kind === "transport" && rLocal.cause).toBeInstanceOf(TypeError);

      const rOwner = await catchMutationError(
        new MutationObserver(qc, {
          ...api.payments.capture.mutationOptions(),
          mutationKey: ["rspc", "foreign"],
        }).mutate({ input: { amountCents: 100, idempotencyKey: "k6" } }),
      );
      expect(rOwner).toMatchObject({ write: "rejected", kind: "transport" });
      expect(rOwner).toBeInstanceOf(RspcTransportError);
      expect(getLog).toEqual([]);

      // 3. Unknown (answered 422 domain error / 401 middleware error without change): rejects typed RspcMutationError, zero refetches.
      expect(await captureFail("unknown-422", "unknown", RspcDomainError)).toMatchObject({
        kind: "domain",
        error: { code: "CardDeclined", reason: "insufficient_funds" },
      });
      expect(await captureFail("unknown-401", "unknown", RspcMiddlewareError)).toMatchObject({
        kind: "middleware",
        error: { code: "Unauthorized" },
      });
      expect(getLog).toEqual([]);

      // 4. Unknown with post-commit `change` on 422: reconciles tagged balance BEFORE rejecting.
      await captureFail("unknown-422-change", "unknown", RspcDomainError);
      expect(getLog).toEqual(["balance"]);
      expect(qc.getQueryData(bOpts.queryKey)).toEqual({ cents: 600 });

      // 5. Unknown unanswered (socket drop & 500 without change): triggers lost-ack conservative recovery BEFORE rejecting.
      getLog.length = 0;
      await captureFail("unknown-drop", "unknown", RspcTransportError);
      expect(getLog).toEqual(["balance", "receipts"]);
      expect(qc.getQueryData(bOpts.queryKey)).toEqual({ cents: 500 });

      getLog.length = 0;
      expect(await captureFail("unknown-500", "unknown", RspcFrameworkError)).toMatchObject({
        code: "Internal",
      });
      expect(getLog).toEqual(["balance", "receipts"]);
      expect(qc.getQueryData(bOpts.queryKey)).toEqual({ cents: 400 });
      expect(selectPending()).toEqual([]);

      // 6. Shared frozen RspcError singleton: cloned cleanly per attempt without mutating the original.
      failAuthProvider = frozenShared;
      const fromProvider = await captureFail("reject-503", "rejected", RspcTransportError);
      failAuthProvider = false;
      const fromTransport = await captureFail("unknown-frozen", "unknown", RspcTransportError);
      expect(fromProvider).not.toBe(frozenShared);
      expect(fromTransport).not.toBe(frozenShared);
      expect(fromProvider).not.toBe(fromTransport);
      expect("write" in frozenShared).toBe(false);
      expect(fromProvider.message).toBe("shared frozen failure");
      expect(fromTransport.kind === "transport" && fromTransport.cause).toBe(frozenShared);
      // Direct custom-transport throw of the same frozen singleton also clones cleanly with write: "unknown".
      const customApi = createTanstackQueryUtils(
        createClient<PaymentProcs>({
          contextHeaders: { auth: "authorization" },
          transport: {
            query: async () => {
              throw frozenShared;
            },
            mutation: async () => {
              throw frozenShared;
            },
          },
        }),
      );
      const fromCustom = await catchMutationError(
        new MutationObserver(qc, customApi.payments.capture.mutationOptions()).mutate({
          input: { amountCents: 10, idempotencyKey: "k-frozen" },
        } as never),
      );
      expect(fromCustom).not.toBe(frozenShared);
      expect(fromCustom).toBeInstanceOf(RspcTransportError);
      expect(fromCustom).toBeInstanceOf(Error);
      expect(types.isNativeError(fromCustom)).toBe(true);
      if (typeof Error.isError === "function") expect(Error.isError(fromCustom)).toBe(true);
      expect(fromCustom.write).toBe("unknown");
      expect(fromCustom.message).toBe("shared frozen failure");
      expect("write" in frozenShared).toBe(false);

      // 7. Native TanStack `retry` gates cleanly on `err.write === "rejected"`: retries 503, never retries socket drop.
      const retryMut = new MutationObserver(
        qc,
        api.payments.capture.mutationOptions({
          retry: (count, err) => count < 2 && err.write === "rejected",
          retryDelay: 0,
        }),
      );
      mode = "retry-503-then-ok";
      expect(
        await retryMut.mutate({ input: { amountCents: 50, idempotencyKey: "k-retry" } }),
      ).toEqual({ txId: "tx-retry", status: "captured" });
      expect(retryOnceAttempts).toBe(2);

      const postsBeforeDrop = postBodies.length;
      mode = "unknown-drop";
      const unretried = await catchMutationError(
        retryMut.mutate({ input: { amountCents: 50, idempotencyKey: "k-noretry" } }),
      );
      expect(unretried.write).toBe("unknown");
      expect(postBodies.length).toBe(postsBeforeDrop + 1);

      // 8. Direct mutationFn invocation without TanStack context also rejects with err.write === "rejected".
      mode = "reject-503";
      const direct = await catchMutationError(
        api.payments.capture
          .mutationOptions()
          .mutationFn({ input: { amountCents: 100, idempotencyKey: "k12" } }),
      );
      expect(direct.write).toBe("rejected");
    } finally {
      for (const stop of stops) stop();
    }
  });

  it("works cleanly in plain mode (freshness: false) for acknowledged, rejected, and lost-ack recovery", async () => {
    let balance = 100;
    let mode: "ok" | "drop" | "503" = "ok";
    const root = createClient<PaymentProcs>({
      contextHeaders: { auth: "authorization" },
      procedureContext: authRequired("balance", "capture"),
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async (url) => {
          if (url.includes("/payments.balance"))
            return json({ type: "ok", data: { cents: balance } });
          if (mode === "ok") {
            balance = 50;
            return json({
              type: "ok",
              data: { txId: "tx-plain", status: "captured" },
              change: { tags: ["Payments/Balance"], evict: [] },
            });
          }
          if (mode === "drop") {
            balance = 25;
            throw new TypeError("lost ack");
          }
          return json({ type: "failure", code: "Unavailable", message: "busy" }, 503);
        },
      }),
    });
    const api = createTanstackQueryUtils(
      withContext(root, { auth: contextHeader("auth", "alice") }),
      { freshness: false },
    );
    const bOpts = api.payments.balance.queryOptions();
    const stop = new QueryObserver(qc, bOpts).subscribe(() => {});
    try {
      await qc.fetchQuery(bOpts);
      const mut = new MutationObserver(qc, api.payments.capture.mutationOptions());

      expect(await mut.mutate({ input: { amountCents: 50, idempotencyKey: "p1" } })).toEqual({
        txId: "tx-plain",
        status: "captured",
      });
      expect(qc.getQueryData(bOpts.queryKey)).toEqual({ cents: 50 });

      mode = "drop";
      const lost = await catchMutationError(
        mut.mutate({ input: { amountCents: 25, idempotencyKey: "p2" } }),
      );
      expect(lost.write).toBe("unknown");
      expect(qc.getQueryData(bOpts.queryKey)).toEqual({ cents: 25 });

      mode = "503";
      const rejected = await catchMutationError(
        mut.mutate({ input: { amountCents: 10, idempotencyKey: "p3" } }),
      );
      expect(rejected.write).toBe("rejected");
    } finally {
      stop();
    }
  });

  it("types useMutation(mutationOptions()) with TData = Out and TError = RspcMutationError<Err, M>", () => {
    function useMutationErrorTypeCheck(
      api: ReturnType<typeof createTanstackQueryUtils<PaymentProcs, AuthContext>>,
    ) {
      const m = useMutation(
        api.payments.capture.mutationOptions({
          retry: (count, err) => count < 2 && err.write === "rejected",
        }),
      );
      expectTypeOf(m.data).toEqualTypeOf<CaptureResult | undefined>();
      expectTypeOf(m.error).toEqualTypeOf<RspcMutationError<PaymentError, AuthMwError> | null>();
      expectTypeOf(m.error).toExtend<RspcError<PaymentError, AuthMwError> | null>();
      expectTypeOf(m.mutateAsync).returns.toEqualTypeOf<Promise<CaptureResult>>();
      if (m.error?.kind === "domain") {
        expectTypeOf(m.error.error).toEqualTypeOf<PaymentError>();
        expectTypeOf(m.error.write).toEqualTypeOf<"rejected" | "unknown">();
      }
      if (m.error?.kind === "middleware") {
        expectTypeOf(m.error.error).toEqualTypeOf<AuthMwError>();
      }
    }
    expect(typeof useMutationErrorTypeCheck).toBe("function");
  });
});

describe("unary-only clients on routers with subscriptions (RSC / server components)", () => {
  type MixedProcedures = {
    posts: {
      list: { kind: "query"; input: null; output: string[]; error: AppError };
      create: {
        kind: "mutation";
        input: { title: string };
        output: { id: number };
        error: AppError;
      };
    };
    events: {
      ticks: { kind: "subscription"; input: number; output: number; error: AppError };
    };
  };

  it("allows unary-only createClient + createTanstackQueryUtils while gating subscribe/streamedQueryOptions/useSubscription/createSubscription", async () => {
    const unaryClient = createClient<MixedProcedures>({
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async () => json({ type: "ok", data: ["a"] }),
      }),
    });
    const unaryApi = createTanstackQueryUtils(unaryClient);
    await expect(qc.fetchQuery(unaryApi.posts.list.queryOptions())).resolves.toEqual(["a"]);
    expect(unaryApi.events.ticks.pathKey()).toEqual(["rspc", "events", "ticks"]);
    expect(unaryApi.events.ticks.subscriptionKey({ input: 1 })).toBeDefined();
    expect(unaryApi.events.ticks.streamedQueryKey({ input: 1 })).toBeDefined();

    // Runtime guard if a JS or type-erased caller invokes subscribe/streamedQueryOptions on a unary client.
    expect(() =>
      // @ts-expect-error unary-only utils forbid .subscribe()
      unaryApi.events.ticks.subscribe({ input: 1 }),
    ).toThrow(RspcTransportError);

    function typeChecks() {
      // @ts-expect-error unary-only client forbids .subscribe()
      unaryClient.events.ticks.subscribe(1);
      // @ts-expect-error unary-only client forbids .iterate()
      unaryClient.events.ticks.iterate(1);
      // @ts-expect-error unary-only utils forbid .subscribe()
      unaryApi.events.ticks.subscribe({ input: 1 });
      // @ts-expect-error unary-only utils forbid .streamedQueryOptions()
      unaryApi.events.ticks.streamedQueryOptions({ input: 1 });
      // @ts-expect-error unary-only utils cannot be passed to useSubscription()
      useSubscription(unaryApi.events.ticks, { input: 1 });
      // @ts-expect-error unary-only utils cannot be passed to createSubscription()
      createSubscription(unaryApi.events.ticks, () => ({ input: 1 }));

      const subClient = createClient<MixedProcedures>({
        transport: httpTransport({
          url: "http://test/rpc",
          subscriptions: subscriptions(),
        }),
      });
      const subApi = createTanstackQueryUtils(subClient);
      void subClient.events.ticks.subscribe(1, { onData() {} });
      void subClient.events.ticks.iterate(1);
      void subApi.events.ticks.subscribe({ input: 1, onData() {} });
      void subApi.events.ticks.streamedQueryOptions({ input: 1 });
      useSubscription(subApi.events.ticks, { input: 1 });
      createSubscription(subApi.events.ticks, () => ({ input: 1 }));

      // React context: default Sub=true accepts subscription-capable client, rejects unary client;
      // explicit Sub=false accepts unary client and rejects useSubscription.
      const subCtx = createRspcContext<MixedProcedures>();
      subCtx.RspcProvider({ client: subClient, children: null });
      // @ts-expect-error default RspcProvider requires a subscription-capable client when router has subscriptions
      subCtx.RspcProvider({ client: unaryClient, children: null });

      const unaryCtx = createRspcContext<MixedProcedures, unknown, false>();
      unaryCtx.RspcProvider({ client: unaryClient, children: null });
      // @ts-expect-error unary React context forbids useSubscription
      useSubscription(unaryCtx.useRspc().events.ticks, { input: 1 });
    }
    expect(typeof typeChecks).toBe("function");
  });
});
