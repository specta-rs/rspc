import {
  type ContextHeaderValue,
  contextHeader,
  createClient,
  type CursorDescriptor,
  type FetchLike,
  httpTransport,
  RspcDomainError,
  type RspcError,
  u64,
  withContext,
} from "@rspc/client";
import {
  dehydrate,
  hydrate,
  type InfiniteData,
  InfiniteQueryObserver,
  MutationObserver,
  onlineManager,
  QueryClient,
  skipToken,
} from "@tanstack/query-core";
import {
  useInfiniteQuery,
  useMutationState,
  useSuspenseInfiniteQuery,
} from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, expectTypeOf, it, vi } from "vitest";

import { freshness } from "./freshness";
import { createTanstackQueryUtils, type Pending, pending } from "./index";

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
}

describe("declarative pagination cursor type checks", () => {
  it("enforces cursor inference, required initialPageParam, and non-JSON codec requirements", () => {
    expect(typeof useCursorTypeChecks).toBe("function");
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
