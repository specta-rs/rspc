import {
  clientRuntime,
  type ContextHeaderValue,
  contextHeader,
  createClient,
  type FetchLike,
  httpTransport,
  type ProcedureCodecs,
  u64,
  withContext,
} from "@rspc/client";
import { MutationCache, MutationObserver, QueryClient, QueryObserver } from "@tanstack/query-core";
import { afterAll, afterEach, beforeEach, describe, expect, it } from "vitest";

import { freshness } from "./freshness";
import { createTanstackQueryUtils } from "./index";
import { applyChangeFeedEvent } from "./invalidation";

// Simulates patched / upstream `@tanstack/query-core` exposing `mutationId` on
// `MutationFunctionContext` (https://github.com/TanStack/query/discussions/12870).
// Restored in `afterAll`.
// oxlint-disable-next-line typescript/unbound-method -- restored and invoked with `.call(this, ...)`
const origBuild = MutationCache.prototype.build;
const wrapCtx = <F>(fn: F, getId: () => number): F => {
  if (typeof fn !== "function") return fn;
  return ((...args: unknown[]) => {
    const last = args.at(-1);
    if (last && typeof last === "object" && "client" in last) {
      args[args.length - 1] = { ...last, mutationId: getId() };
    }
    return (fn as (...a: unknown[]) => unknown)(...args);
  }) as unknown as F;
};
MutationCache.prototype.build = function patchedBuild(client, options, state) {
  let mutId = -1;
  const wrapped = {
    ...options,
    ...(options.onMutate ? { onMutate: wrapCtx(options.onMutate, () => mutId) } : {}),
    ...(options.mutationFn ? { mutationFn: wrapCtx(options.mutationFn, () => mutId) } : {}),
  };
  const mutation = origBuild.call(this, client, wrapped as never, state as never);
  mutId = mutation.mutationId;
  const origSetOptions = mutation.setOptions.bind(mutation);
  mutation.setOptions = (next) => {
    origSetOptions({
      ...next,
      ...(next.onMutate ? { onMutate: wrapCtx(next.onMutate, () => mutId) } : {}),
      ...(next.mutationFn ? { mutationFn: wrapCtx(next.mutationFn, () => mutId) } : {}),
    });
  };
  return mutation as never;
};

afterAll(() => {
  MutationCache.prototype.build = origBuild;
});

type Todo = { id: number; title: string };
type Procs = {
  todos: {
    byId: { kind: "query"; input: number; output: Todo; error: never };
    byWideId: { kind: "query"; input: string; output: { id: string; title: string }; error: never };
    byIdNoSfm: { kind: "query"; input: number; output: Todo; error: never };
    list: { kind: "query"; input: null; output: Todo[]; error: never };
    unrelated: { kind: "query"; input: null; output: string; error: never };
    create: { kind: "mutation"; input: { title: string }; output: { id: number }; error: never };
    createUnit: { kind: "mutation"; input: null; output: { id: number }; error: never };
    createNested: {
      kind: "mutation";
      input: null;
      output: { todo: { id: number } };
      error: never;
    };
    createScalar: { kind: "mutation"; input: null; output: number; error: never };
    createWide: { kind: "mutation"; input: null; output: { item: { id: string } }; error: never };
    createNoSfm: { kind: "mutation"; input: null; output: { id: number }; error: never };
    createNoInv: { kind: "mutation"; input: null; output: { id: number }; error: never };
  };
};

type ScopedProcs = {
  scoped: {
    byId: {
      kind: "query";
      input: number;
      output: Todo;
      error: never;
      context: { tenant: ContextHeaderValue<"tenant"> };
    };
    create: {
      kind: "mutation";
      input: null;
      output: { id: number };
      error: never;
      context: { tenant: ContextHeaderValue<"tenant">; auth: ContextHeaderValue<"auth"> };
    };
  };
};

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });

const singleFlight = {
  queries: [
    ["todos", "byId"],
    ["todos", "byWideId"],
    ["todos", "list"],
    ["todos", "unrelated"],
  ],
  mutations: [
    ["todos", "create"],
    ["todos", "createUnit"],
    ["todos", "createNested"],
    ["todos", "createScalar"],
    ["todos", "createWide"],
  ],
  nonInvalidatingMutations: [["todos", "createNoInv"]],
};

let qc: QueryClient;
beforeEach(() => {
  qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity, retry: false } } });
});
afterEach(() => qc.clear());

describe("post-create .fromResult() with ctx.mutationId", () => {
  it("cold-seeds detail with full ETag/rev/tags in 1 POST / 0 GETs and preserves ref on unchanged refetch", async () => {
    const requests: { method: string; url: string; etag?: string | null; refresh?: unknown }[] = [];
    const fetch: FetchLike = async (url, init) => {
      const method = init?.method ?? "GET";
      const headers = new Headers(init?.headers);
      if (method === "POST") {
        const body = JSON.parse(String(init?.body));
        requests.push({ method, url, refresh: body.refresh });
        return json({
          type: "ok",
          data: { id: 42 },
          change: { scope: "s1", from: "e1:1", rev: "e1:2", tags: ["Todos"], evict: [] },
          refreshed: [
            {
              index: 0,
              input: 42,
              data: { id: 42, title: "hello" },
              fresh: { scope: "s1", rev: "e1:2", tags: ["Todos/42"], etag: "et-42" },
            },
            {
              index: 1,
              data: [{ id: 42, title: "hello" }],
              fresh: { scope: "s1", rev: "e1:2", tags: ["Todos"], etag: "et-list-2" },
            },
          ],
        });
      }
      requests.push({ method, url, etag: headers.get("x-rspc-etag") });
      if (url.includes("todos.list")) {
        return json({
          type: "ok",
          data: [],
          fresh: { scope: "s1", rev: "e1:1", tags: ["Todos"], etag: "et-list-1" },
        });
      }
      expect(headers.get("x-rspc-etag")).toBe("et-42");
      return json({
        type: "ok",
        unchanged: true,
        fresh: { scope: "s1", rev: "e1:3", tags: ["Todos/42"], etag: "et-42" },
      });
    };

    const client = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch }),
    });
    const api = createTanstackQueryUtils(client, { freshness: freshness({ singleFlight: true }) });

    const listOpts = api.todos.list.queryOptions();
    const unsubList = new QueryObserver(qc, listOpts).subscribe(() => {});
    await qc.fetchQuery(listOpts);
    expect(requests.length).toBe(1);

    const created = await new MutationObserver(
      qc,
      api.todos.create.mutationOptions({
        refresh: [client.todos.byId.fromResult("id")],
      }),
    ).mutate({ input: { title: "hello" } });
    unsubList();

    expect(created).toEqual({ id: 42 });
    expect(requests[1]?.refresh).toEqual([
      { path: ["todos", "byId"], from: ["id"] },
      { path: ["todos", "list"], input: null, etag: "et-list-1", tags: ["Todos"] },
    ]);

    const detailOpts = api.todos.byId.queryOptions({ input: 42 });
    const seeded = await qc.ensureQueryData(detailOpts);
    expect(seeded).toEqual({ id: 42, title: "hello" });
    expect(requests.length).toBe(2);

    const refetched = await qc.fetchQuery({ ...detailOpts, staleTime: 0 });
    expect(refetched).toBe(seeded);
    expect(requests[2]?.etag).toBe("et-42");
  });

  it("supports bare scalar .fromResult(), nested paths, u64/bigint codecs, and no-change mutations", async () => {
    const codecs = {
      todos: {
        byWideId: {
          input: u64,
          output: {
            decode: (w: { id: string; title: string }) => ({
              id: u64.decode(w.id),
              title: w.title,
            }),
          },
        },
        createWide: {
          output: {
            decode: (w: { item: { id: string } }) => ({ item: { id: u64.decode(w.item.id) } }),
          },
        },
      },
    } satisfies ProcedureCodecs<Procs>;

    const wide = "9007199254740993";
    const fetch: FetchLike = async (url) => {
      if (url.includes("createWide")) {
        return json({
          type: "ok",
          data: { item: { id: wide } },
          refreshed: [
            {
              index: 0,
              input: wide,
              data: { id: wide, title: "big" },
              fresh: { tags: ["Wide"], etag: "w1" },
            },
          ],
        });
      }
      if (url.includes("createNested")) {
        return json({
          type: "ok",
          data: { todo: { id: 9 } },
          refreshed: [{ index: 0, input: 9, data: { id: 9, title: "nested" } }],
        });
      }
      return json({
        type: "ok",
        data: 7,
        refreshed: [{ index: 0, input: 7, data: { id: 7, title: "scalar" } }],
      });
    };

    const client = createClient<Procs, typeof codecs>({
      codecs,
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch }),
    });
    const api = createTanstackQueryUtils(client, { freshness: freshness({ singleFlight: true }) });

    const w = await new MutationObserver(
      qc,
      api.todos.createWide.mutationOptions({
        refresh: [client.todos.byWideId.fromResult("item", "id")],
      }),
    ).mutate({ input: null });
    expect(w.item.id).toBe(9007199254740993n);
    expect(qc.getQueryData(api.todos.byWideId.queryKey({ input: 9007199254740993n }))).toEqual({
      id: 9007199254740993n,
      title: "big",
    });

    await new MutationObserver(
      qc,
      api.todos.createNested.mutationOptions({
        refresh: [client.todos.byId.fromResult("todo", "id")],
      }),
    ).mutate({ input: null });
    expect(qc.getQueryData(api.todos.byId.queryKey({ input: 9 }))).toEqual({
      id: 9,
      title: "nested",
    });

    await new MutationObserver(
      qc,
      api.todos.createScalar.mutationOptions({
        refresh: [client.todos.byId.fromResult()],
      }),
    ).mutate({ input: null });
    expect(qc.getQueryData(api.todos.byId.queryKey({ input: 7 }))).toEqual({
      id: 7,
      title: "scalar",
    });
  });

  it("blocks pre-logout cold leaks on async onMutate + qc.clear() + identical replacement (variables === undefined)", async () => {
    const m1OnMutateGate = Promise.withResolvers<void>();
    const m2OnMutateGate = Promise.withResolvers<void>();
    let calls = 0;
    const fetch: FetchLike = async () => {
      const id = ++calls;
      return json({
        type: "ok",
        data: { id },
        refreshed: [{ index: 0, input: id, data: { id, title: `user-${id}` } }],
      });
    };
    const client = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch }),
    });
    const api = createTanstackQueryUtils(client, { freshness: freshness({ singleFlight: true }) });

    let run = 0;
    const base = api.todos.createUnit.mutationOptions({
      refresh: [client.todos.byId.fromResult("id")],
      async onMutate() {
        const which = ++run;
        await (which === 1 ? m1OnMutateGate.promise : m2OnMutateGate.promise);
      },
    });
    const p1 = new MutationObserver(qc, base).mutate(undefined);
    qc.clear(); // User A logs out while m1 awaits onMutate
    // User B starts identical mutation m2: it sits in MutationCache as `status: "pending"`
    // with the exact same mutationKey, mutationFn, and variables === undefined.
    const p2 = new MutationObserver(qc, base).mutate(undefined);
    m1OnMutateGate.resolve();
    const r1 = await p1;
    // m1 ran while m2 was pending in MutationCache, yet m1 MUST NOT borrow m2's identity!
    expect(qc.getQueryData(api.todos.byId.queryKey({ input: r1.id }))).toBeUndefined();

    m2OnMutateGate.resolve();
    const r2 = await p2;
    expect(qc.getQueryData(api.todos.byId.queryKey({ input: r2.id }))).toEqual({
      id: r2.id,
      title: `user-${r2.id}`,
    });
  });

  it("handles surgical mutationCache.remove(m1), Solid onMutate:undefined + qc.clear(), wrapped mutationFn + setOptions, and added-listener races", async () => {
    const g1 = Promise.withResolvers<void>();
    const g2 = Promise.withResolvers<void>();
    let n = 0;
    const fetch: FetchLike = async () => {
      const id = ++n;
      await (id === 1 ? g1.promise : g2.promise);
      return json({
        type: "ok",
        data: { id },
        refreshed: [
          {
            index: 0,
            input: id,
            data: { id, title: `item-${id}` },
            fresh: { tags: ["T"], etag: `e${id}` },
          },
        ],
      });
    };
    const client = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch }),
    });
    const api = createTanstackQueryUtils(client, { freshness: freshness({ singleFlight: true }) });
    const opts = api.todos.createUnit.mutationOptions({
      refresh: [client.todos.byId.fromResult("id")],
    });

    // 1. Solid-style onMutate: undefined + surgical mutationCache.remove(m1)
    const p1 = new MutationObserver(qc, { ...opts, onMutate: undefined }).mutate(undefined);
    const [m1] = qc.getMutationCache().getAll();
    if (m1) qc.getMutationCache().remove(m1);
    g1.resolve();
    await p1;
    expect(qc.getQueryData(api.todos.byId.queryKey({ input: 1 }))).toBeUndefined();

    // 2. Wrapped mutationFn + mid-flight setOptions swap still publishes cleanly
    const obs = new MutationObserver(qc, {
      ...opts,
      mutationFn: (v, c) => opts.mutationFn(v, c),
    });
    const p2 = obs.mutate(undefined);
    obs.setOptions({
      ...opts,
      mutationKey: ["custom-swapped-key"],
      mutationFn: (v, c) => opts.mutationFn(v, c),
    });
    g2.resolve();
    await p2;
    expect(qc.getQueryData(api.todos.byId.queryKey({ input: 2 }))).toEqual({
      id: 2,
      title: "item-2",
    });

    // 3. Sync qc.clear() inside QueryCache `added` listener removes cold entry immediately
    let clearOnce = true;
    const unsubClear = qc.getQueryCache().subscribe((ev) => {
      if (ev.type === "added" && clearOnce) {
        clearOnce = false;
        qc.clear();
      }
    });
    const fetchImmediate: FetchLike = async () =>
      json({
        type: "ok",
        data: { id: 100 },
        refreshed: [
          {
            index: 0,
            input: 100,
            data: { id: 100, title: "cleared" },
            fresh: { tags: ["T"], etag: "e100" },
          },
        ],
      });
    const c2 = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch: fetchImmediate }),
    });
    const a2 = createTanstackQueryUtils(c2, { freshness: freshness({ singleFlight: true }) });
    await new MutationObserver(
      qc,
      a2.todos.createUnit.mutationOptions({ refresh: [c2.todos.byId.fromResult("id")] }),
    ).mutate(undefined);
    unsubClear();
    expect(qc.getQueryData(a2.todos.byId.queryKey({ input: 100 }))).toBeUndefined();

    // 4. Sync qc.setQueryData() inside `added` listener owns the entry and skips ETag certification
    let sawRefetchEtag: string | null = "unset";
    const fetchOverwrite: FetchLike = async (_url, init) => {
      if (init?.method === "POST") {
        return json({
          type: "ok",
          data: { id: 101 },
          refreshed: [
            {
              index: 0,
              input: 101,
              data: { id: 101, title: "server" },
              fresh: { tags: ["T"], etag: "e101" },
            },
          ],
        });
      }
      sawRefetchEtag = new Headers(init?.headers).get("x-rspc-etag");
      return json({ type: "ok", data: { id: 101, title: "refetched" } });
    };
    const c3 = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch: fetchOverwrite }),
    });
    const a3 = createTanstackQueryUtils(c3, { freshness: freshness({ singleFlight: true }) });
    let overwriteOnce = true;
    const unsubWrite = qc.getQueryCache().subscribe((ev) => {
      if (ev.type === "added" && overwriteOnce) {
        overwriteOnce = false;
        qc.setQueryData(a3.todos.byId.queryKey({ input: 101 }), {
          id: 101,
          title: "listener-owned",
        });
      }
    });
    await new MutationObserver(
      qc,
      a3.todos.createUnit.mutationOptions({ refresh: [c3.todos.byId.fromResult("id")] }),
    ).mutate(undefined);
    unsubWrite();
    expect(qc.getQueryData(a3.todos.byId.queryKey({ input: 101 }))).toEqual({
      id: 101,
      title: "listener-owned",
    });
    await qc.fetchQuery({ ...a3.todos.byId.queryOptions({ input: 101 }), staleTime: 0 });
    expect(sawRefetchEtag).toBeNull();
  });

  it("blocks unversioned cold slot after concurrent versioned SSE eviction, preserves warm dedup, and ignores unrelated query GC", async () => {
    const postStarted = Promise.withResolvers<void>();
    const postGate = Promise.withResolvers<void>();
    const fetch1: FetchLike = async (_url, init) => {
      if (init?.method !== "POST") return json({ type: "ok", data: "old" });
      postStarted.resolve();
      await postGate.promise;
      return json({
        type: "ok",
        data: { id: 42 },
        refreshed: [{ index: 0, input: 42, data: { id: 42, title: "secret-42" } }],
      });
    };

    const client = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch: fetch1 }),
    });
    const api = createTanstackQueryUtils(client, { freshness: freshness({ singleFlight: true }) });

    // 1. Concurrent versioned SSE eviction bumps writes.generation and blocks unversioned cold slot.
    const p1 = new MutationObserver(
      qc,
      api.todos.createUnit.mutationOptions({ refresh: [client.todos.byId.fromResult("id")] }),
    ).mutate(undefined);
    await postStarted.promise;
    await applyChangeFeedEvent(qc, clientRuntime(client), ["rspc"], {
      type: "change",
      event: { scope: "s1", from: "e1:1", rev: "e1:2", tags: [], evict: ["Secret/42"] },
    });
    postGate.resolve();
    await p1;
    expect(qc.getQueryData(api.todos.byId.queryKey({ input: 42 }))).toBeUndefined();

    // 1b. Concurrent SSE resync bumps writes.generation and blocks unversioned cold slot.
    const resyncStarted = Promise.withResolvers<void>();
    const resyncGate = Promise.withResolvers<void>();
    const cResync = createClient<Procs>({
      singleFlight,
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async () => {
          resyncStarted.resolve();
          await resyncGate.promise;
          return json({
            type: "ok",
            data: { id: 43 },
            refreshed: [{ index: 0, input: 43, data: { id: 43, title: "stale-43" } }],
          });
        },
      }),
    });
    const aResync = createTanstackQueryUtils(cResync, {
      freshness: freshness({ singleFlight: true }),
    });
    const pResync = new MutationObserver(
      qc,
      aResync.todos.createUnit.mutationOptions({ refresh: [cResync.todos.byId.fromResult("id")] }),
    ).mutate(undefined);
    await resyncStarted.promise;
    await applyChangeFeedEvent(qc, clientRuntime(cResync), ["rspc"], {
      type: "resync",
      scope: "s1",
      rev: "e2:1",
    });
    resyncGate.resolve();
    await pResync;
    expect(qc.getQueryData(aResync.todos.byId.queryKey({ input: 43 }))).toBeUndefined();

    // 2. Warm entry removed while POST is in flight is NOT resurrected by publishCold.
    const post2Started = Promise.withResolvers<void>();
    const gate2 = Promise.withResolvers<void>();
    const fetch2: FetchLike = async (_url, init) => {
      if (init?.method !== "POST") {
        return json({
          type: "ok",
          data: { id: 5, title: "v1" },
          fresh: { tags: ["Todos/5"], etag: "e5" },
        });
      }
      post2Started.resolve();
      await gate2.promise;
      return json({
        type: "ok",
        data: { id: 5 },
        change: { tags: ["Todos/5"], evict: [] },
        refreshed: [
          {
            index: 0,
            input: 5,
            data: { id: 5, title: "v2" },
            fresh: { tags: ["Todos/5"], etag: "e5-2" },
          },
        ],
      });
    };
    const c2 = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch: fetch2 }),
    });
    const a2 = createTanstackQueryUtils(c2, { freshness: freshness({ singleFlight: true }) });
    const byId5 = a2.todos.byId.queryOptions({ input: 5 });
    const unsub5 = new QueryObserver(qc, byId5).subscribe(() => {});
    await qc.fetchQuery(byId5);
    const p2 = new MutationObserver(
      qc,
      a2.todos.createUnit.mutationOptions({ refresh: [c2.todos.byId.fromResult("id")] }),
    ).mutate(undefined);
    await post2Started.promise;
    unsub5();
    qc.removeQueries({ queryKey: a2.todos.byId.queryKey({ input: 5 }) });
    gate2.resolve();
    await p2;
    expect(qc.getQueryData(a2.todos.byId.queryKey({ input: 5 }))).toBeUndefined();

    // 3. Unrelated inactive query removed (simulating TanStack gcTime) does NOT break cold publish.
    const post3Started = Promise.withResolvers<void>();
    const gate3 = Promise.withResolvers<void>();
    const fetch3: FetchLike = async (_url, init) => {
      if (init?.method !== "POST") return json({ type: "ok", data: "old" });
      post3Started.resolve();
      await gate3.promise;
      return json({
        type: "ok",
        data: { id: 88 },
        refreshed: [{ index: 0, input: 88, data: { id: 88, title: "fresh-88" } }],
      });
    };
    const c3 = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch: fetch3 }),
    });
    const a3 = createTanstackQueryUtils(c3, { freshness: freshness({ singleFlight: true }) });
    await qc.fetchQuery(a3.todos.unrelated.queryOptions());
    const p3 = new MutationObserver(
      qc,
      a3.todos.createUnit.mutationOptions({ refresh: [c3.todos.byId.fromResult("id")] }),
    ).mutate(undefined);
    await post3Started.promise;
    qc.removeQueries({ queryKey: a3.todos.unrelated.queryKey() });
    gate3.resolve();
    await p3;
    expect(qc.getQueryData(a3.todos.byId.queryKey({ input: 88 }))).toEqual({
      id: 88,
      title: "fresh-88",
    });
  });

  it("enforces fail-fast setup guards, defensive refresh copy, context subset scoping, and per-call missing mutationId guard", async () => {
    let posts = 0;
    const fetch: FetchLike = async () => {
      posts++;
      return json({
        type: "ok",
        data: { id: 3 },
        refreshed: [{ index: 0, input: 3, data: { id: 3, title: "scoped" } }],
      });
    };
    const client = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch }),
    });
    const other = createClient<Procs>({
      singleFlight,
      transport: httpTransport({ url: "http://test/rpc", fetch }),
    });
    const api = createTanstackQueryUtils(client, { freshness: freshness({ singleFlight: true }) });
    const plainApi = createTanstackQueryUtils(other, { freshness: false });

    // Fail-fast setup validation
    expect(() =>
      plainApi.todos.createUnit.mutationOptions({ refresh: [other.todos.byId.fromResult("id")] }),
    ).toThrow(TypeError);
    expect(() =>
      api.todos.createNoSfm.mutationOptions({ refresh: [client.todos.byId.fromResult("id")] }),
    ).toThrow(TypeError);
    expect(() =>
      api.todos.createNoInv.mutationOptions({ refresh: [client.todos.byId.fromResult("id")] }),
    ).toThrow(TypeError);
    expect(() =>
      api.todos.createUnit.mutationOptions({ refresh: [client.todos.byIdNoSfm.fromResult("id")] }),
    ).toThrow(TypeError);
    expect(() =>
      api.todos.createUnit.mutationOptions({
        rspc: { headers: { "x-custom": "1" } },
        refresh: [client.todos.byId.fromResult("id")],
      }),
    ).toThrow(TypeError);
    expect(() =>
      api.todos.createUnit.mutationOptions({ refresh: [other.todos.byId.fromResult("id")] }),
    ).toThrow(TypeError);
    expect(() =>
      api.todos.createUnit.mutationOptions({
        refresh: [client.todos.byId.at(1) as never],
      }),
    ).toThrow(TypeError);

    // Defensive copy of caller's refresh array
    const arr = [client.todos.byId.fromResult("id")];
    const opts = api.todos.createUnit.mutationOptions({ refresh: arr });
    arr.push(other.todos.byId.fromResult("id"));
    await new MutationObserver(qc, opts).mutate(undefined);
    expect(qc.getQueryData(api.todos.byId.queryKey({ input: 3 }))).toEqual({
      id: 3,
      title: "scoped",
    });

    // Context subset scoping via withContext
    const scopedRoot = createClient<ScopedProcs>({
      singleFlight: {
        queries: [["scoped", "byId"]],
        mutations: [["scoped", "create"]],
      },
      contextHeaders: { tenant: "x-tenant", auth: "authorization" },
      procedureContext: [
        [["scoped", "byId"], [["tenant", true]]],
        [
          ["scoped", "create"],
          [
            ["tenant", true],
            ["auth", true],
          ],
        ],
      ],
      transport: httpTransport({ url: "http://test/rpc", fetch }),
    });
    const tenant = contextHeader("tenant", "acme");
    const auth = contextHeader("auth", "Bearer tok");
    const scopedClient = withContext(scopedRoot, { tenant, auth });
    const scopedApi = createTanstackQueryUtils(scopedClient, {
      freshness: freshness({ singleFlight: true }),
    });
    await new MutationObserver(
      qc,
      scopedApi.scoped.create.mutationOptions({
        refresh: [scopedClient.scoped.byId.fromResult("id")],
      }),
    ).mutate({ input: null });
    expect(qc.getQueryData(scopedApi.scoped.byId.queryKey({ input: 3 }))).toEqual({
      id: 3,
      title: "scoped",
    });

    // Per-call guard rejects missing ctx.mutationId BEFORE dispatching POST (0 network calls).
    const beforePosts = posts;
    await expect(
      opts.mutationFn(undefined, {
        client: qc,
        meta: undefined,
        mutationKey: opts.mutationKey,
      }),
    ).rejects.toThrow(TypeError);
    expect(posts).toBe(beforePosts);
  });
});
