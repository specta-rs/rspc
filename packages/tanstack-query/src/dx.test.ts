import {
  createClient,
  type CursorDescriptor,
  type FetchLike,
  httpTransport,
  RspcDomainError,
  type RspcError,
  u64,
} from "@rspc/client";
import {
  dehydrate,
  hydrate,
  type InfiniteData,
  InfiniteQueryObserver,
  MutationObserver,
  QueryClient,
  skipToken,
} from "@tanstack/query-core";
import { useInfiniteQuery, useSuspenseInfiniteQuery } from "@tanstack/react-query";
import { describe, expect, expectTypeOf, it, vi } from "vitest";

import { freshness } from "./freshness";
import { createTanstackQueryUtils } from "./index";

type AppError = { code: "Boom" };

type ItemPage = {
  items: string[];
  nextCursor: string | null;
};

type FalsyNumPage = {
  items: string[];
  nextCursor: number | null;
};

type FalsyStrPage = {
  items: string[];
  nextCursor: string | null;
};

type NestedBiDirPage = {
  items: string[];
  pageInfo: {
    endCursor: string | null;
    startCursor: string | null;
  };
};

type BigIntPage = {
  items: string[];
  nextCursor: string | null;
};

type CursorProcedures = {
  posts: {
    list: {
      kind: "query";
      input: { limit: number; cursor: string | null };
      output: ItemPage;
      error: AppError;
      cursor: {
        field: "cursor";
        next: readonly ["nextCursor"];
        initial: "null";
        nextOptional: false;
      };
    };
    cursorOnly: {
      kind: "query";
      input: { cursor: string | null };
      output: ItemPage;
      error: AppError;
      cursor: {
        field: "cursor";
        next: readonly ["nextCursor"];
        initial: "null";
        nextOptional: false;
      };
    };
    omitInitial: {
      kind: "query";
      input: { tag: string; after?: string };
      output: { items: string[]; next?: string };
      error: AppError;
      cursor: {
        field: "after";
        next: readonly ["next"];
        initial: "omit";
        nextOptional: true;
      };
    };
    requiredInitial: {
      kind: "query";
      input: { after: string; limit: number };
      output: ItemPage;
      error: AppError;
      cursor: {
        field: "after";
        next: readonly ["nextCursor"];
        initial: "required";
        nextOptional: false;
      };
    };
    falsyNum: {
      kind: "query";
      input: { offset: number | null };
      output: FalsyNumPage;
      error: AppError;
      cursor: {
        field: "offset";
        next: readonly ["nextCursor"];
        initial: "null";
        nextOptional: false;
      };
    };
    falsyStr: {
      kind: "query";
      input: { token: string | null };
      output: FalsyStrPage;
      error: AppError;
      cursor: {
        field: "token";
        next: readonly ["nextCursor"];
        initial: "null";
        nextOptional: false;
      };
    };
    nestedBiDir: {
      kind: "query";
      input: { limit: number; cursor: string | null };
      output: NestedBiDirPage;
      error: AppError;
      cursor: {
        field: "cursor";
        next: readonly ["pageInfo", "endCursor"];
        previous: readonly ["pageInfo", "startCursor"];
        initial: "null";
        nextOptional: false;
      };
    };
    bigCursor: {
      kind: "query";
      input: { cursor: string | null };
      output: BigIntPage;
      error: AppError;
      cursor: {
        field: "cursor";
        next: readonly ["nextCursor"];
        initial: "null";
        nextOptional: false;
      };
    };
    bump: {
      kind: "mutation";
      input: null;
      output: boolean;
      error: AppError;
    };
  };
};

const CURSOR_TABLE: readonly (readonly [readonly string[], CursorDescriptor])[] = [
  [
    ["posts", "list"],
    { field: "cursor", next: ["nextCursor"], initial: "null", nextOptional: false },
  ],
  [
    ["posts", "cursorOnly"],
    { field: "cursor", next: ["nextCursor"], initial: "null", nextOptional: false },
  ],
  [
    ["posts", "omitInitial"],
    { field: "after", next: ["next"], initial: "omit", nextOptional: true },
  ],
  [
    ["posts", "requiredInitial"],
    { field: "after", next: ["nextCursor"], initial: "required", nextOptional: false },
  ],
  [
    ["posts", "falsyNum"],
    { field: "offset", next: ["nextCursor"], initial: "null", nextOptional: false },
  ],
  [
    ["posts", "falsyStr"],
    { field: "token", next: ["nextCursor"], initial: "null", nextOptional: false },
  ],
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
  [
    ["posts", "bigCursor"],
    { field: "cursor", next: ["nextCursor"], initial: "null", nextOptional: false },
  ],
];

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("plain tier vs freshness tier wiring guards", () => {
  type PlainProcs = {
    count: { kind: "query"; input: null; output: number; error: AppError };
    secret: { kind: "query"; input: null; output: string; error: AppError };
    bump: { kind: "mutation"; input: null; output: boolean; error: AppError };
  };

  it("throws an actionable TypeError when server declares freshness or singleFlight and freshness option is omitted", () => {
    const freshClient = createClient<PlainProcs>({
      features: { freshness: true },
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async () => jsonResponse({ type: "ok", data: 1 }),
      }),
    });
    expect(() => createTanstackQueryUtils(freshClient)).toThrow(/@rspc\/tanstack-query\/freshness/);
    expect(() => createTanstackQueryUtils(freshClient, { freshness: false })).not.toThrow();

    const sfmClient = createClient<PlainProcs>({
      singleFlight: { queries: [["count"]], mutations: [["bump"]] },
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async () => jsonResponse({ type: "ok", data: 1 }),
      }),
    });
    expect(() => createTanstackQueryUtils(sfmClient)).toThrow(/@rspc\/tanstack-query\/freshness/);
  });

  it("rejects mixing plain mode and freshness() on the same client root", () => {
    const client = createClient<PlainProcs>({
      features: { freshness: true },
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async () => jsonResponse({ type: "ok", data: 1 }),
      }),
    });
    createTanstackQueryUtils(client, { freshness: false });
    expect(() => createTanstackQueryUtils(client, { freshness: freshness() })).toThrow(
      /mix plain and freshness/,
    );
  });

  it("conservatively invalidates and evicts under baseKey on unexpected change / err.change in freshness: false mode", async () => {
    let mode: "invalidate" | "evict" | "err-evict" = "invalidate";
    let countVal = 1;
    const client = createClient<PlainProcs>({
      features: { freshness: true },
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async (url) => {
          if (url.endsWith("/count")) {
            return jsonResponse({ type: "ok", data: countVal });
          }
          if (url.endsWith("/secret")) {
            return jsonResponse({ type: "ok", data: "top-secret" });
          }
          if (mode === "invalidate") {
            countVal = 2;
            return jsonResponse({
              type: "ok",
              data: true,
              change: { scope: "s1", from: "e1:0", rev: "e1:1", tags: ["Count"], evict: [] },
            });
          }
          if (mode === "evict") {
            return jsonResponse({
              type: "ok",
              data: true,
              change: { scope: "s1", from: "e1:1", rev: "e1:2", tags: [], evict: ["Secret"] },
            });
          }
          return jsonResponse(
            {
              type: "error",
              error: { code: "Boom" },
              change: { scope: "s1", from: "e1:2", rev: "e1:3", tags: [], evict: ["Secret"] },
            },
            422,
          );
        },
      }),
    });

    const api = createTanstackQueryUtils(client, { freshness: false, baseKey: ["app"] });
    const qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });
    qc.setQueryData(["unrelated"], "untouched");
    await qc.fetchQuery(api.count.queryOptions());
    await qc.fetchQuery(api.secret.queryOptions());

    const mut = new MutationObserver(qc, api.bump.mutationOptions());

    // 1. Unexpected result.change (tags only) conservatively invalidates under baseKey.
    mode = "invalidate";
    await expect(mut.mutate(undefined)).resolves.toBe(true);
    expect(qc.getQueryState(api.count.queryKey())?.isInvalidated).toBe(true);
    expect(qc.getQueryState(["unrelated"])?.isInvalidated).toBe(false);

    // 2. Unexpected result.change with evict clears queries under baseKey without throwing post-commit.
    mode = "evict";
    await expect(mut.mutate(undefined)).resolves.toBe(true);
    expect(qc.getQueryData(api.secret.queryKey())).toBeUndefined();
    expect(qc.getQueryData(["unrelated"])).toBe("untouched");

    // 3. Rejection with err.change also conservatively evicts under baseKey.
    await qc.fetchQuery(api.secret.queryOptions());
    expect(qc.getQueryData(api.secret.queryKey())).toBe("top-secret");
    mode = "err-evict";
    await expect(mut.mutate(undefined)).rejects.toBeInstanceOf(RspcDomainError);
    expect(qc.getQueryData(api.secret.queryKey())).toBeUndefined();
    qc.clear();
  });
});

describe("declarative pagination cursors", () => {
  it("auto-infers initialPageParam, getNextPageParam, queryKey, and infiniteQueryFilter", async () => {
    const seenInputs: unknown[] = [];
    const fetchMock: FetchLike = async (url) => {
      const input = JSON.parse(new URL(url, "http://test").searchParams.get("input")!) as {
        limit: number;
        cursor: string | null;
      };
      seenInputs.push(input);
      if (input.cursor === null) {
        return jsonResponse({ type: "ok", data: { items: ["a", "b"], nextCursor: "p2" } });
      }
      return jsonResponse({ type: "ok", data: { items: ["c"], nextCursor: null } });
    };

    const client = createClient<CursorProcedures>({
      cursors: CURSOR_TABLE,
      transport: httpTransport({ url: "http://test/rpc", fetch: fetchMock }),
    });
    const api = createTanstackQueryUtils(client);
    const qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });

    const opts = api.posts.list.infiniteQueryOptions({ input: { limit: 2 } });
    expect(opts.queryKey).toEqual(api.posts.list.infiniteQueryKey({ input: { limit: 2 } }));

    const data = await qc.fetchInfiniteQuery({ ...opts, pages: 3 });
    expect(data.pages).toEqual([
      { items: ["a", "b"], nextCursor: "p2" },
      { items: ["c"], nextCursor: null },
    ]);
    expect(data.pageParams).toEqual([null, "p2"]);
    expect(seenInputs).toEqual([
      { limit: 2, cursor: null },
      { limit: 2, cursor: "p2" },
    ]);

    // infiniteQueryFilter matches both exact input and procedure-wide invalidation.
    await qc.invalidateQueries(api.posts.list.infiniteQueryFilter({ input: { limit: 2 } }));
    expect(qc.getQueryState(opts.queryKey)?.isInvalidated).toBe(true);

    // Cursor-only query supports zero-arg infiniteQueryOptions() & infiniteQueryKey().
    const zeroOpts = api.posts.cursorOnly.infiniteQueryOptions();
    expect(zeroOpts.queryKey).toEqual(api.posts.cursorOnly.infiniteQueryKey());
    const zeroData = await qc.fetchInfiniteQuery(zeroOpts);
    expect(zeroData.pages[0]?.items).toEqual(["a", "b"]);
    qc.clear();
  });

  it("omits the cursor field on page 0 for initial: 'omit' and requires initialPageParam for initial: 'required'", async () => {
    const seenOmit: Record<string, unknown>[] = [];
    const seenReq: Record<string, unknown>[] = [];
    const client = createClient<CursorProcedures>({
      cursors: CURSOR_TABLE,
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async (url) => {
          const input = JSON.parse(
            new URL(url, "http://test").searchParams.get("input")!,
          ) as Record<string, unknown>;
          if (url.includes("/posts.omitInitial")) {
            seenOmit.push(input);
            return jsonResponse({
              type: "ok",
              data: "after" in input ? { items: ["p2"] } : { items: ["p1"], next: "c1" },
            });
          }
          seenReq.push(input);
          return jsonResponse({
            type: "ok",
            data:
              input.after === "start"
                ? { items: ["r1"], nextCursor: "r2" }
                : { items: ["r2"], nextCursor: null },
          });
        },
      }),
    });
    const api = createTanstackQueryUtils(client);
    const qc = new QueryClient();

    const omitData = await qc.fetchInfiniteQuery({
      ...api.posts.omitInitial.infiniteQueryOptions({ input: { tag: "rust" } }),
      pages: 3,
    });
    expect(omitData.pages).toEqual([{ items: ["p1"], next: "c1" }, { items: ["p2"] }]);
    expect(seenOmit).toEqual([{ tag: "rust" }, { tag: "rust", after: "c1" }]);
    expect("after" in seenOmit[0]).toBe(false);

    const reqData = await qc.fetchInfiniteQuery({
      ...api.posts.requiredInitial.infiniteQueryOptions({
        input: { limit: 10 },
        initialPageParam: "start",
      }),
      pages: 3,
    });
    expect(reqData.pages.map((p) => p.items)).toEqual([["r1"], ["r2"]]);
    expect(seenReq).toEqual([
      { limit: 10, after: "start" },
      { limit: 10, after: "r2" },
    ]);
    qc.clear();
  });

  it("preserves falsy cursor values (0 and empty string) without stopping pagination prematurely", async () => {
    const numInputs: unknown[] = [];
    const strInputs: unknown[] = [];
    const client = createClient<CursorProcedures>({
      cursors: CURSOR_TABLE,
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async (url) => {
          const input = JSON.parse(new URL(url, "http://test").searchParams.get("input")!) as {
            offset?: number | null;
            token?: string | null;
          };
          if (url.includes("/posts.falsyNum")) {
            numInputs.push(input.offset);
            if (input.offset === null) {
              return jsonResponse({ type: "ok", data: { items: ["first"], nextCursor: 0 } });
            }
            return jsonResponse({ type: "ok", data: { items: ["zero-page"], nextCursor: null } });
          }
          strInputs.push(input.token);
          if (input.token === null) {
            return jsonResponse({ type: "ok", data: { items: ["first"], nextCursor: "" } });
          }
          return jsonResponse({
            type: "ok",
            data: { items: ["empty-str-page"], nextCursor: null },
          });
        },
      }),
    });
    const api = createTanstackQueryUtils(client);
    const qc = new QueryClient();

    const numData = await qc.fetchInfiniteQuery({
      ...api.posts.falsyNum.infiniteQueryOptions(),
      pages: 3,
    });
    expect(numData.pages.map((p) => p.items)).toEqual([["first"], ["zero-page"]]);
    expect(numData.pageParams).toEqual([null, 0]);
    expect(numInputs).toEqual([null, 0]);

    const strData = await qc.fetchInfiniteQuery({
      ...api.posts.falsyStr.infiniteQueryOptions(),
      pages: 3,
    });
    expect(strData.pages.map((p) => p.items)).toEqual([["first"], ["empty-str-page"]]);
    expect(strData.pageParams).toEqual([null, ""]);
    expect(strInputs).toEqual([null, ""]);
    qc.clear();
  });

  it("supports nested cursor paths and bidirectional previous cursors", async () => {
    const client = createClient<CursorProcedures>({
      cursors: CURSOR_TABLE,
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async (url) => {
          const input = JSON.parse(new URL(url, "http://test").searchParams.get("input")!) as {
            cursor: string | null;
          };
          if (input.cursor === null) {
            return jsonResponse({
              type: "ok",
              data: { items: ["m1"], pageInfo: { startCursor: "prev-0", endCursor: "next-2" } },
            });
          }
          if (input.cursor === "next-2") {
            return jsonResponse({
              type: "ok",
              data: { items: ["m2"], pageInfo: { startCursor: "prev-1", endCursor: null } },
            });
          }
          return jsonResponse({
            type: "ok",
            data: { items: ["m0"], pageInfo: { startCursor: null, endCursor: "next-1" } },
          });
        },
      }),
    });
    const api = createTanstackQueryUtils(client);
    const qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });

    const opts = api.posts.nestedBiDir.infiniteQueryOptions({ input: { limit: 1 } });
    const observer = new InfiniteQueryObserver(qc, opts);
    const stop = observer.subscribe(() => {});
    try {
      await vi.waitFor(() => expect(observer.getCurrentResult().data?.pages).toHaveLength(1));
      await observer.fetchNextPage();
      await observer.fetchPreviousPage();
      expect(observer.getCurrentResult().data?.pages.map((p) => p.items)).toEqual([
        ["m0"],
        ["m1"],
        ["m2"],
      ]);
      expect(observer.getCurrentResult().data?.pageParams).toEqual(["prev-0", null, "next-2"]);
    } finally {
      stop();
      qc.clear();
    }
  });

  it("encodes non-JSON bigint cursors via cursor codec, keeping pageParams JSON-safe through dehydrate/hydrate", async () => {
    const seenWire: unknown[] = [];
    const codecs = {
      posts: {
        bigCursor: {
          input: {
            encode: (v: { cursor: bigint | null }) => ({
              cursor: v.cursor === null ? null : u64.encode(v.cursor),
            }),
            decode: (v: { cursor: string | null }) => ({
              cursor: v.cursor === null ? null : u64.decode(v.cursor),
            }),
          },
          output: {
            encode: (v: { items: string[]; nextCursor: bigint | null }) => ({
              items: v.items,
              nextCursor: v.nextCursor === null ? null : u64.encode(v.nextCursor),
            }),
            decode: (v: { items: string[]; nextCursor: string | null }) => ({
              items: v.items,
              nextCursor: v.nextCursor === null ? null : u64.decode(v.nextCursor),
            }),
          },
        },
      },
    };

    const client = createClient<CursorProcedures, typeof codecs>({
      codecs,
      cursors: CURSOR_TABLE,
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async (url) => {
          const input = JSON.parse(new URL(url, "http://test").searchParams.get("input")!) as {
            cursor: string | null;
          };
          seenWire.push(input.cursor);
          if (input.cursor === null) {
            return jsonResponse({
              type: "ok",
              data: { items: ["first"], nextCursor: "9007199254740993" },
            });
          }
          return jsonResponse({
            type: "ok",
            data: { items: ["second"], nextCursor: null },
          });
        },
      }),
    });
    const api = createTanstackQueryUtils(client);
    const qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });

    const opts = api.posts.bigCursor.infiniteQueryOptions({ cursor: u64 });
    const data = await qc.fetchInfiniteQuery({ ...opts, pages: 3 });
    expect(data.pages).toEqual([
      { items: ["first"], nextCursor: 9007199254740993n },
      { items: ["second"], nextCursor: null },
    ]);
    // Wire-encoded JSON-safe pageParams survive JSON.stringify(dehydrate()) without throwing!
    expect(data.pageParams).toEqual([null, "9007199254740993"]);
    expect(seenWire).toEqual([null, "9007199254740993"]);

    const serialized = JSON.stringify(
      dehydrate(qc, {
        serializeData: (d) =>
          d && typeof d === "object" && "pages" in d
            ? {
                ...(d as InfiniteData<
                  { items: string[]; nextCursor: bigint | null },
                  string | null
                >),
                pages: (
                  d as InfiniteData<{ items: string[]; nextCursor: bigint | null }, string | null>
                ).pages.map((p) => ({
                  items: p.items,
                  nextCursor: p.nextCursor === null ? null : p.nextCursor.toString(),
                })),
              }
            : d,
      }),
    );
    const restored = new QueryClient();
    hydrate(restored, JSON.parse(serialized));
    expect(
      restored.getQueryData<InfiniteData<unknown, string | null>>(opts.queryKey)?.pageParams,
    ).toEqual([null, "9007199254740993"]);
    qc.clear();
    restored.clear();
  });

  it("disables infinite SFM offers when caller overrides getNextPageParam on a declarative cursor procedure", async () => {
    const refreshOffers: unknown[] = [];
    const client = createClient<CursorProcedures>({
      cursors: CURSOR_TABLE,
      features: { freshness: true },
      singleFlight: { queries: [["posts", "list"]], mutations: [["posts", "bump"]] },
      freshness: {
        queries: [{ path: ["posts", "list"], reads: ["Posts"], paginated: true }],
      },
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async (url, init) => {
          if (url.includes("/posts.bump")) {
            refreshOffers.push(JSON.parse(String(init?.body)).refresh);
            return jsonResponse({
              type: "ok",
              data: true,
              change: { scope: "s1", from: "e1:0", rev: "e1:1", tags: ["Posts"], evict: [] },
            });
          }
          return jsonResponse({
            type: "ok",
            data: { items: ["a"], nextCursor: "p2" },
            fresh: { scope: "s1", rev: "e1:0", tags: ["Posts"], etag: "et-0" },
          });
        },
      }),
    });

    const api = createTanstackQueryUtils(client, {
      freshness: freshness({ singleFlight: true }),
    });
    const qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });

    // Custom getNextPageParam disagrees with server cursor stepper -> must NOT offer infinite SFM!
    const customOpts = api.posts.list.infiniteQueryOptions({
      input: { limit: 1 },
      getNextPageParam: () => "custom-next",
    });
    const obs = new InfiniteQueryObserver(qc, customOpts);
    const stop = obs.subscribe(() => {});
    try {
      await vi.waitFor(() => expect(obs.getCurrentResult().data?.pages).toHaveLength(1));
      await new MutationObserver(qc, api.posts.bump.mutationOptions()).mutate();
      expect(refreshOffers).toEqual([undefined]);
    } finally {
      stop();
      qc.clear();
    }
  });
});

// Compile-time type checks for declarative cursors (never called at runtime).
function useCursorTypeChecks(
  api: ReturnType<typeof createTanstackQueryUtils<CursorProcedures>>,
  bigApi: ReturnType<
    typeof createTanstackQueryUtils<{
      posts: {
        bigCursor: {
          kind: "query";
          input: { cursor: bigint | null };
          output: { items: string[]; nextCursor: bigint | null };
          error: AppError;
          cursor: {
            field: "cursor";
            next: readonly ["nextCursor"];
            initial: "null";
            nextOptional: false;
          };
        };
      };
    }>
  >,
  maybeLimit: number | undefined,
) {
  // Standard JSON cursor inference
  const iq = useInfiniteQuery(api.posts.list.infiniteQueryOptions({ input: { limit: 10 } }));
  expectTypeOf(iq.data).toEqualTypeOf<InfiniteData<ItemPage, string | null> | undefined>();
  expectTypeOf(iq.error).toEqualTypeOf<RspcError<AppError> | null>();

  const siq = useSuspenseInfiniteQuery(
    api.posts.list.infiniteQueryOptions({ input: { limit: 10 } }),
  );
  expectTypeOf(siq.data).toEqualTypeOf<InfiniteData<ItemPage, string | null>>();

  // Cursor-only zero-arg call
  const zero = useInfiniteQuery(api.posts.cursorOnly.infiniteQueryOptions());
  expectTypeOf(zero.data).toEqualTypeOf<InfiniteData<ItemPage, string | null> | undefined>();

  // skipToken works on useInfiniteQuery, rejected on useSuspenseInfiniteQuery
  const skipped = useInfiniteQuery(
    api.posts.list.infiniteQueryOptions(
      maybeLimit !== undefined ? { input: { limit: maybeLimit } } : skipToken,
    ),
  );
  expectTypeOf(skipped.data).toEqualTypeOf<InfiniteData<ItemPage, string | null> | undefined>();
  // @ts-expect-error skipToken is disallowed in useSuspenseInfiniteQuery
  useSuspenseInfiniteQuery(api.posts.list.infiniteQueryOptions(skipToken));

  // initial: "required" requires initialPageParam
  api.posts.requiredInitial.infiniteQueryOptions({
    input: { limit: 10 },
    initialPageParam: "start",
  });
  // @ts-expect-error initialPageParam is required when cursor.initial === "required"
  api.posts.requiredInitial.infiniteQueryOptions({ input: { limit: 10 } });

  // Non-JSON bigint cursor requires `cursor` WireCodec option
  const bigOk = useInfiniteQuery(bigApi.posts.bigCursor.infiniteQueryOptions({ cursor: u64 }));
  expectTypeOf(bigOk.data).toEqualTypeOf<
    InfiniteData<{ items: string[]; nextCursor: bigint | null }, string | null> | undefined
  >();
  // @ts-expect-error bigint cursor requires a WireCodec (`cursor: u64`)
  bigApi.posts.bigCursor.infiniteQueryOptions();
}

describe("declarative pagination cursor type checks", () => {
  it("enforces cursor inference, required initialPageParam, and non-JSON codec requirements", () => {
    expect(typeof useCursorTypeChecks).toBe("function");
  });
});
