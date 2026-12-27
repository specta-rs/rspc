import {
  type ChangeFeedEvent,
  clientRuntime,
  createClient,
  type FreshQueryOptions,
  httpTransport,
  type QueryResult,
  RspcDomainError,
  type RspcError,
  RspcFrameworkError,
  RspcTransportError,
  type SubscriptionCapableTransport,
  u64,
  withContext,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import {
  dehydrate,
  hydrate,
  InfiniteQueryObserver,
  MutationObserver,
  QueryClient,
  QueryObserver,
} from "@tanstack/query-core";
import { describe, expect, it, vi } from "vitest";

import { attachChangeFeed, freshness } from "./freshness";
import { EMPTY_SCOPE_MACHINE, MAX_GAP_RANGES, reduceScope } from "./freshness-machine";
import {
  type ChangeFeedTestProcedure,
  changeEv,
  feedSseFrame,
  freshOk,
  freshUnchanged,
  mockTransport,
  mutOk,
  pageOk,
  setupFreshness,
  tick,
} from "./freshness.test-helpers";
import { createTanstackQueryUtils } from "./index";
import { getFreshnessStore } from "./invalidation";

type TestProcedures = {
  changes: ChangeFeedTestProcedure;
  user: { changes: ChangeFeedTestProcedure };
  org: { changes: ChangeFeedTestProcedure };
  todos: {
    get: {
      kind: "query";
      input: number;
      output: { id: number; done: boolean };
      error: string;
    };
    list: {
      kind: "query";
      input: { cursor: number | null };
      output: { items: number[]; nextCursor: number | null };
      error: string;
    };
    count: {
      kind: "query";
      input: null;
      output: { total: number };
      error: string;
    };
    secret: { kind: "query"; input: null; output: string; error: string };
    complete: { kind: "mutation"; input: number; output: null; error: string };
    revoke: { kind: "mutation"; input: null; output: null; error: string };
  };
};

const listOptsFor = (
  utils: ReturnType<typeof createTanstackQueryUtils<TestProcedures>>,
  extra?: { maxPages?: number },
) =>
  utils.todos.list.infiniteQueryOptions({
    input: (cursor: number | null) => ({ cursor }),
    initialPageParam: null as number | null,
    getNextPageParam: (last) => last.nextCursor,
    ...extra,
  });

const setupTodoSfm = (
  transport: SubscriptionCapableTransport,
  ...queries: ("count" | "list" | "get")[]
) =>
  setupFreshness<TestProcedures>(transport, {
    client: {
      singleFlight: {
        queries: queries.map((q) => ["todos", q]),
        mutations: [["todos", "complete"]],
      },
      freshness: {
        queries: queries.map((q) =>
          q === "list"
            ? { path: ["todos", q], reads: ["Todo"], paginated: true }
            : { path: ["todos", q], reads: ["Todo"] },
        ),
      },
    },
    utils: { singleFlight: true },
  });

describe("@rspc/tanstack-query freshness engine", () => {
  it("shares one pending handshake and releases its scope with the last lease", async () => {
    const { transport } = mockTransport({
      async queryFresh() {
        return freshOk("secret", "e1:0", ["Secret"], "sec");
      },
    });
    const { utils, qc, client } = setupFreshness<TestProcedures>(transport);
    await qc.fetchQuery(utils.todos.secret.queryOptions());
    const store = getFreshnessStore(qc, clientRuntime(client));
    const headers = async () => ({});
    const first = attachChangeFeed(qc, utils.changes, { headers });
    const second = attachChangeFeed(qc, utils.changes, { headers });
    expect(store.getScopeMachine("s1")?.connections).toHaveLength(1);
    first.unsubscribe();
    expect(store.getScopeMachine("s1")?.connections).toHaveLength(1);
    second.unsubscribe();
    expect(store.getScopeMachine("s1")?.connections).toHaveLength(0);
  });

  it("applies a surviving feed's eviction after a second path bound to the same scope closes", async () => {
    const feeds: ((ev: ChangeFeedEvent) => void)[] = [];
    const { transport } = mockTransport({
      async queryFresh() {
        return freshOk("secret", "e1:0", ["Secret"], "sec");
      },
      subscription(_path, _input, opts) {
        feeds.push(opts!.onData!);
        return { unsubscribe() {} };
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport);
    const opts = utils.todos.secret.queryOptions();
    await qc.fetchQuery(opts);
    const observer = new QueryObserver(qc, { ...opts, enabled: false });
    const stop = observer.subscribe(() => {});
    const older = attachChangeFeed(qc, utils.user.changes);
    feeds[0]({ type: "ready", scope: "s1", rev: "e1:0" });
    const newer = attachChangeFeed(qc, utils.org.changes);
    feeds[1]({ type: "ready", scope: "s1", rev: "e1:0" });
    await vi.waitFor(() => {
      expect(older.getSnapshot().status).toBe("live");
      expect(newer.getSnapshot().status).toBe("live");
    });
    newer.unsubscribe();
    expect(observer.getCurrentResult().data).toBe("secret");
    feeds[0]({ type: "change", event: changeEv("e1:0", "e1:1", [], ["Secret"]) });
    expect(observer.getCurrentResult().data).toBeUndefined();
    expect(older.getSnapshot().status).toBe("live");
    older.unsubscribe();
    stop();
  });

  describe.each(["disabled", "failed refetch"])("mounted secret with %s", (mode) => {
    async function mountSecret() {
      let revoked = false;
      const cursors: (string | undefined)[] = [];
      const { transport, emit } = mockTransport({
        async queryFresh() {
          if (revoked) throw new RspcTransportError("read failed");
          return freshOk("secret", "e1:0", ["Secret"], "sec");
        },
        async mutation(_path, input) {
          const seq = Number(input);
          return mutOk(
            changeEv(`e1:${seq - 1}`, `e1:${seq}`, ["Todo"], seq === 1 ? ["Secret"] : []),
          );
        },
        subscription(_path, _input, opts) {
          cursors.push(opts?.lastEventId);
          return { unsubscribe() {} };
        },
      });
      const { utils, qc } = setupFreshness<TestProcedures>(transport, {
        queries: { retry: false },
      });
      const opts = utils.todos.secret.queryOptions();
      await qc.fetchQuery(opts);
      const observer = new QueryObserver(qc, { ...opts, enabled: mode !== "disabled" });
      const stop = observer.subscribe(() => {});
      revoked = true;
      const feed = attachChangeFeed(qc, utils.changes);
      emit({ type: "ready", scope: "s1", rev: "e1:0" });
      const mutation = new MutationObserver(qc, utils.todos.complete.mutationOptions());
      const receipt = (input: number) => mutation.mutate(input);
      return { observer, stop, feed, emit, cursors, receipt };
    }

    it.each(["insert", "split"])(
      "replays the oldest eviction after gap %s overflow",
      async (overflow) => {
        const { observer, stop, feed, cursors, receipt } = await mountSecret();
        // Skipping 2 leaves (0, 3] to split once all 32 ranges are occupied.
        for (let seq = overflow === "split" ? 4 : 2; seq <= 2 * (MAX_GAP_RANGES + 1); seq += 2) {
          await receipt(seq);
        }
        if (overflow === "split") await receipt(2);
        expect(observer.getCurrentResult().data).toBe("secret");
        if (mode === "failed refetch") expect(observer.getCurrentResult().isError).toBe(true);
        feed.reconnect();
        expect(cursors.at(-1)).toBe("e1:0");
        await receipt(1);
        expect(observer.getCurrentResult().data).toBeUndefined();
        feed.unsubscribe();
        stop();
      },
    );

    it("clears pre-gap data before resync advances reconnect past the missing eviction", async () => {
      const { observer, stop, feed, emit, cursors } = await mountSecret();
      emit({ type: "change", event: changeEv("e1:0", "e1:1", ["Todo"]) });
      emit({ type: "change", event: changeEv("e1:2", "e1:3", ["Todo"]) });
      if (mode === "failed refetch")
        await vi.waitFor(() => expect(observer.getCurrentResult().isError).toBe(true));
      expect(observer.getCurrentResult().data).toBe("secret");
      emit({ type: "resync", scope: "s1", rev: "e1:3" });
      expect(observer.getCurrentResult().data).toBeUndefined();
      feed.reconnect();
      expect(cursors.at(-1)).toBe("e1:3");
      expect(observer.getCurrentResult().data).toBeUndefined();
      feed.unsubscribe();
      stop();
    });
  });

  it("preserves exact JS object ref on unchanged: true and drops/restores ETag on manual optimistic setQueryData", async () => {
    const seenEtags: (string | undefined)[] = [];
    let serverValue = { total: 5 };
    let serverEtag = "etag-v1";
    const { transport } = mockTransport({
      async queryFresh(_p, _i, opts) {
        seenEtags.push(opts?.etag);
        return opts?.etag === serverEtag
          ? freshUnchanged("e1:1", ["Todo"], serverEtag)
          : freshOk({ ...serverValue }, "e1:1", ["Todo"], serverEtag);
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      client: {
        freshness: {
          queries: [{ path: ["todos", "count"], reads: ["Todo"] }],
        },
      },
      queries: { staleTime: 0 },
    });
    const opts = utils.todos.count.queryOptions();

    const initial = await qc.fetchQuery(opts);
    expect(initial).toEqual({ total: 5 });
    expect(await qc.fetchQuery(opts)).toBe(initial);
    expect(seenEtags).toEqual([undefined, "etag-v1"]);

    qc.setQueryData(opts.queryKey, { total: 6 });
    const afterOpt = await qc.fetchQuery(opts);
    expect(seenEtags).toEqual([undefined, "etag-v1", undefined]);
    expect(afterOpt).toEqual({ total: 5 });

    qc.setQueryData(opts.queryKey, { total: 99 });
    const rolledBack = qc.setQueryData(opts.queryKey, afterOpt);
    expect(await qc.fetchQuery(opts)).toBe(rolledBack);
    expect(seenEtags).toEqual([undefined, "etag-v1", undefined, "etag-v1"]);

    serverValue = { total: 7 };
    serverEtag = "etag-v2";
    expect(await qc.fetchQuery(opts)).toEqual({ total: 7 });
  });

  it("distinguishes a sparse rollback from a certified dense array", async () => {
    const etags: (string | undefined)[] = [];
    const { transport } = mockTransport({
      async queryFresh(_path, _input, opts) {
        etags.push(opts?.etag);
        return opts?.etag
          ? freshUnchanged("e1:1", ["Todo"], "dense")
          : freshOk([1], "e1:1", ["Todo"], "dense");
      },
    });
    const { utils, qc } = setupFreshness<{
      values: { kind: "query"; input: null; output: number[]; error: string };
    }>(transport, { queries: { structuralSharing: false, staleTime: 0 } });
    const opts = utils.values.queryOptions();
    await qc.fetchQuery(opts);
    qc.setQueryData(opts.queryKey, [2]);
    const sparse: number[] = [];
    sparse.length = 1;
    qc.setQueryData(opts.queryKey, sparse);
    expect(await qc.fetchQuery(opts)).toStrictEqual([1]);
    expect(etags).toEqual([undefined, undefined]);
  });

  it("demotes validators on data-changing setState and restores only an exact rollback", async () => {
    const etags: (string | undefined)[] = [];
    const { transport } = mockTransport({
      async queryFresh(_path, _input, opts) {
        etags.push(opts?.etag);
        return opts?.etag
          ? freshUnchanged("e1:1", ["Todo"], "original")
          : freshOk({ total: 1 }, "e1:1", ["Todo"], "original");
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, { queries: { staleTime: 0 } });
    const opts = utils.todos.count.queryOptions();
    await qc.fetchQuery(opts);
    const q = qc.getQueryCache().find({ queryKey: opts.queryKey })!;
    q.setState({ dataUpdatedAt: 1 });
    await qc.fetchQuery(opts);
    q.setState({ data: { total: 2 } });
    expect(await qc.fetchQuery(opts)).toEqual({ total: 1 });
    q.setState({ data: { total: 3 } });
    q.setState({ data: { total: 1 } });
    await qc.fetchQuery(opts);
    expect(etags).toEqual([undefined, "original", undefined, "original"]);
  });

  it.each(["nested write", "no fresh metadata"])(
    "never reuses a validator after SFM with %s",
    async (mode) => {
      const etags: (string | undefined)[] = [];
      const { transport } = mockTransport({
        async queryFresh(_path, _input, opts) {
          etags.push(opts?.etag);
          return etags.length === 1
            ? freshOk({ total: 1 }, "e1:0", ["Todo"], "original")
            : freshOk({ total: 2 }, "e1:1", ["Todo"], "current");
        },
        async mutation(_path, _input, opts) {
          expect(opts?.refresh?.[0]?.etag).toBe("original");
          const fresh = { scope: "s1", rev: "e1:1", tags: ["Todo"], etag: "inline" };
          return mode === "nested write"
            ? mutOk(changeEv("e1:0", "e1:1", ["Todo"]), [{ index: 0, data: { total: 2 }, fresh }])
            : mutOk({ tags: ["Todo"], evict: [] }, [{ index: 0, data: { total: 2 } }]);
        },
      });
      const { utils, qc } = setupTodoSfm(transport, "count");
      const opts = utils.todos.count.queryOptions();
      await qc.fetchQuery(opts);
      const observer = new QueryObserver(qc, opts);
      const stop = observer.subscribe(() => {});
      const unsubscribe = qc.getQueryCache().subscribe((event) => {
        if (
          mode === "nested write" &&
          event.type === "updated" &&
          event.action.type === "success" &&
          event.action.manual
        ) {
          unsubscribe();
          qc.setQueryData(opts.queryKey, { total: 3 });
        }
      });
      await new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(1);
      expect(qc.getQueryData(opts.queryKey)).toEqual({ total: mode === "nested write" ? 3 : 2 });
      await observer.refetch({ throwOnError: true });
      expect(etags).toEqual([undefined, undefined]);
      unsubscribe();
      stop();
    },
  );

  it("never certifies a synchronous QueryObserver replacement or leaks ETag into immediate refetch", async () => {
    const etags: (string | undefined)[] = [];
    let refetchPromise: Promise<unknown> | undefined;
    const { transport } = mockTransport({
      async queryFresh(_path, _input, opts) {
        etags.push(opts?.etag);
        if (opts?.etag === "etag-A") return freshUnchanged("e1:1", ["Todo"], "etag-A");
        return freshOk(
          { total: etags.length },
          `e1:${etags.length}`,
          ["Todo"],
          `etag-${etags.length === 1 ? "A" : "C"}`,
        );
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, { queries: { staleTime: 0 } });
    const opts = utils.todos.count.queryOptions();
    const observer = new QueryObserver(qc, { ...opts, enabled: false });
    let replaced = false;
    const stop = observer.subscribe((res) => {
      if (!replaced && res.data?.total === 1) {
        replaced = true;
        qc.setQueryData(opts.queryKey, { total: 999 });
        refetchPromise = observer.refetch({ throwOnError: true });
      }
    });
    await observer.refetch({ throwOnError: true });
    await refetchPromise;
    expect(qc.getQueryData(opts.queryKey)).toEqual({ total: 2 });
    expect(etags).toEqual([undefined, undefined]);
    stop();
  });

  it("rejects mismatched unchanged validators in infinite and scalar SFM and falls back to refetch", async () => {
    let rev = "e1:1";
    let listFetches = 0;
    let countFetches = 0;
    const { transport } = mockTransport({
      async queryFresh(path, input) {
        if (path.join(".") === "todos.count") {
          countFetches++;
          return freshOk({ total: countFetches }, rev, ["Todo"], `c-${countFetches}`);
        }
        listFetches++;
        const cursor = (input as { cursor: number | null }).cursor ?? 0;
        return cursor === 0
          ? freshOk({ items: [listFetches], nextCursor: 1 }, rev, ["Todo"], `p0-${listFetches}`)
          : freshOk({ items: [2], nextCursor: null }, rev, ["Todo"], "p1");
      },
      async mutation() {
        rev = "e1:2";
        return mutOk(changeEv("e1:1", "e1:2", ["Todo"]), [
          {
            index: 0,
            pages: [
              { unchanged: true, etag: "wrong-etag" },
              { data: { items: [20], nextCursor: null }, etag: "p1-v2" },
            ],
            fresh: { scope: "s1", rev: "e1:2", tags: ["Todo"], etag: "combo" },
          },
          {
            index: 1,
            unchanged: true,
            fresh: { scope: "s1", rev: "e1:2", tags: ["Todo"], etag: "wrong-c" },
          },
        ]);
      },
    });
    const { utils, qc } = setupTodoSfm(transport, "list", "count");
    const infOpts = listOptsFor(utils);
    const infObs = new InfiniteQueryObserver(qc, infOpts);
    const cntOpts = utils.todos.count.queryOptions();
    const stop = [infObs.subscribe(() => {}), new QueryObserver(qc, cntOpts).subscribe(() => {})];
    await infObs.refetch();
    await infObs.fetchNextPage();
    await qc.fetchQuery(cntOpts);
    listFetches = 0;
    countFetches = 0;
    await new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(1);
    await tick(20);
    expect(listFetches).toBe(2);
    expect(countFetches).toBe(1);
    for (const s of stop) s();
  });

  it("keeps healthy active queries SWR across resync and epoch rotation, clearing only disabled, static, or failing ones", async () => {
    let failSecret = false;
    let total = 1;
    let epoch = "e1";
    let seq = 0;
    const { transport, emit } = mockTransport({
      async queryFresh(path) {
        if (path.join(".") === "todos.secret") {
          if (failSecret) throw new RspcTransportError("gone", { status: 500 });
          return freshOk("secret", `${epoch}:${seq}`, ["Secret"], "sec");
        }
        return freshOk({ total }, `${epoch}:${seq}`, ["Todo"], `cnt-${total}`);
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, { queries: { retry: false } });
    const countOpts = utils.todos.count.queryOptions();
    const secretOpts = utils.todos.secret.queryOptions();
    const countObs = new QueryObserver(qc, countOpts);
    const secretObs = new QueryObserver(qc, secretOpts);
    const seenCount: unknown[] = [];
    const stops = [
      countObs.subscribe((r) => seenCount.push(r.data)),
      secretObs.subscribe(() => {}),
    ];
    await qc.fetchQuery(countOpts);
    await qc.fetchQuery(secretOpts);
    const feed = attachChangeFeed(qc, utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });

    // Same-epoch resync: healthy active `count` stays SWR (never undefined), failing `secret` clears.
    seenCount.length = 0;
    total = 2;
    seq = 5;
    failSecret = true;
    emit({ type: "resync", scope: "s1", rev: "e1:5" });
    await vi.waitFor(() => expect(countObs.getCurrentResult().data).toEqual({ total: 2 }));
    expect(seenCount.every((v) => v !== undefined)).toBe(true);
    await vi.waitFor(() => expect(secretObs.getCurrentResult().data).toBeUndefined());

    // Epoch rotation with disabled observer clears immediately.
    failSecret = false;
    await qc.fetchQuery(secretOpts);
    const disabledObs = new QueryObserver(qc, { ...secretOpts, enabled: false });
    stops.forEach((s) => s());
    const stopDisabled = disabledObs.subscribe(() => {});
    epoch = "e2";
    emit({ type: "resync", scope: "s1", rev: "e2:0" });
    expect(disabledObs.getCurrentResult().data).toBeUndefined();
    stopDisabled();
    feed.unsubscribe();
  });

  it("rejects causally stale responses BEFORE inserting into cache while accepting disjoint writes", async () => {
    let resolveSlow!: (v: QueryResult) => void;
    let queryCalls = 0;
    const { transport } = mockTransport({
      async queryFresh(path) {
        queryCalls++;
        if (path.join(".") === "todos.get" && queryCalls === 1) {
          return new Promise<QueryResult>((r) => {
            resolveSlow = r;
          });
        }
        return freshOk({ id: 1, done: true }, "e1:2", ["Todo/Id/1"], "fresh-2");
      },
      async mutation() {
        return mutOk(changeEv("e1:1", "e1:2", ["Todo/Id/1"]));
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      client: {
        freshness: {
          queries: [{ path: ["todos", "get"], reads: ["Todo"] }],
        },
      },
    });
    const seen: unknown[] = [];
    const qOpts = utils.todos.get.queryOptions({ input: 1 });
    const stop = new QueryObserver(qc, qOpts).subscribe((res) => {
      if (res.data !== undefined) seen.push(res.data);
    });

    const slow = qc.fetchQuery(qOpts);
    await Promise.resolve();
    await new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(1);
    resolveSlow(freshOk({ id: 1, done: false }, "e1:1", ["Todo/Id/1"], "stale-1"));

    expect(await slow).toEqual({ id: 1, done: true });
    expect(seen.every((v) => (v as { done: boolean }).done)).toBe(true);
    expect(qc.getQueryData(qOpts.queryKey)).toEqual({ id: 1, done: true });
    stop();
  });

  it("refreshes paginated infinite queries in 1 RTT preserving unchanged page refs and handles evict + SSE echo dedup", async () => {
    let secretFetches = 0;
    let listFetches = 0;
    const { transport, emit } = mockTransport({
      async queryFresh(path, input) {
        if (path.join(".") === "todos.secret") {
          secretFetches++;
          return freshOk("top-secret", "e1:0", ["Secret"], "sec-1");
        }
        listFetches++;
        return ((input as { cursor: number | null }).cursor ?? 0) === 0
          ? freshOk({ items: [1, 2], nextCursor: 2 }, "e1:0", ["Todo"], "p0")
          : freshOk({ items: [3, 4], nextCursor: null }, "e1:0", ["Todo"], "p1");
      },
      async mutation(path, _input, opts) {
        if (path.join(".") === "todos.revoke") {
          return mutOk(changeEv("e1:1", "e1:2", [], ["Secret"]));
        }
        expect(opts?.refresh?.[0]?.pages).toBe(2);
        expect(opts?.refresh?.[0]?.etags).toEqual(["p0", "p1"]);
        return mutOk(changeEv("e1:0", "e1:1", ["Todo"]), [
          {
            index: 0,
            pages: [
              { unchanged: true, etag: "p0" },
              { data: { items: [30, 4], nextCursor: null }, etag: "p1-v2" },
            ],
            fresh: {
              scope: "s1",
              rev: "e1:1",
              tags: ["Todo"],
              etag: "combo-1",
            },
          },
        ]);
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      client: {
        singleFlight: {
          queries: [["todos", "list"]],
          mutations: [
            ["todos", "complete"],
            ["todos", "revoke"],
          ],
        },
        freshness: {
          queries: [
            { path: ["todos", "list"], reads: ["Todo"], paginated: true },
            { path: ["todos", "secret"], reads: ["Secret"] },
          ],
        },
      },
      utils: { singleFlight: true },
    });
    const feed = attachChangeFeed(qc, utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });

    const infOpts = listOptsFor(utils);
    const infObs = new InfiniteQueryObserver(qc, infOpts);
    const stopInf = infObs.subscribe(() => {});
    await infObs.refetch();
    await infObs.fetchNextPage();
    const page0Ref = qc.getQueryData(infOpts.queryKey)!.pages[0];

    const secOpts = utils.todos.secret.queryOptions();
    await qc.fetchQuery(secOpts);

    listFetches = 0;
    await new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(3);
    const afterInf = qc.getQueryData(infOpts.queryKey)!;
    expect(listFetches).toBe(0);
    expect(afterInf.pages[0]).toBe(page0Ref);
    expect(afterInf.pages[1]).toEqual({ items: [30, 4], nextCursor: null });
    expect(afterInf.pageParams).toEqual([null, 2]);

    emit({ type: "change", event: changeEv("e1:0", "e1:1", ["Todo"]) });
    await tick(15);
    expect(listFetches).toBe(0);

    await new MutationObserver(qc, utils.todos.revoke.mutationOptions()).mutate();
    expect(qc.getQueryCache().find({ queryKey: secOpts.queryKey })).toBeUndefined();
    expect(secretFetches).toBe(1);
    stopInf();
    feed.unsubscribe();
  });

  it("does NOT swallow SSE evictions after an unrelated query observes a newer rev, clears mounted QueryObserver immediately, and revives on re-grant", async () => {
    let revoked = false;
    let secretRev = "e1:0";
    const { transport, emit } = mockTransport({
      async queryFresh(path) {
        if (path.join(".") === "todos.secret") {
          if (revoked) throw new RspcTransportError("Forbidden", { status: 403 });
          return freshOk("revoked-secret", secretRev, ["Secret"], "sec-0");
        }
        return freshOk({ total: 10 }, "e1:1", ["Todo"], "cnt-1");
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      queries: { retry: false },
    });
    const feed = attachChangeFeed(qc, utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });

    const secOpts = utils.todos.secret.queryOptions();
    const secObs = new QueryObserver(qc, secOpts);
    const stop = secObs.subscribe(() => {});
    await qc.fetchQuery(secOpts);
    await qc.fetchQuery(utils.todos.count.queryOptions());

    revoked = true;
    emit({ type: "change", event: changeEv("e1:0", "e1:1", [], ["Secret"]) });
    expect(secObs.getCurrentResult().data).toBeUndefined();
    await tick();
    expect(secObs.getCurrentResult().status).toBe("error");
    expect(secObs.getCurrentResult().data).toBeUndefined();

    revoked = false;
    secretRev = "e1:2";
    emit({ type: "change", event: changeEv("e1:1", "e1:2", ["Secret"]) });
    await tick();
    expect(secObs.getCurrentResult().status).toBe("success");
    expect(secObs.getCurrentResult().data).toBe("revoked-secret");
    stop();
    feed.unsubscribe();
  });

  it("throws retryable RspcTransportError instead of caching stale data after 3 consecutive stale responses", async () => {
    let attempts = 0;
    const { transport } = mockTransport({
      async queryFresh() {
        attempts++;
        return freshOk({ id: 1, done: false }, "e1:0", ["Todo/Id/1"], "stale-0");
      },
      async mutation() {
        return mutOk(changeEv("e1:0", "e1:1", ["Todo/Id/1"]));
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      queries: { retry: false },
    });
    await new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(1);

    const qOpts = utils.todos.get.queryOptions({ input: 1 });
    await expect(qc.fetchQuery(qOpts)).rejects.toBeInstanceOf(RspcTransportError);
    expect(attempts).toBe(3);
    expect(qc.getQueryData(qOpts.queryKey)).toBeUndefined();
  });

  it.each(["replace", "append"])(
    "resumes at the oldest retained infinite page after %s",
    async (mode) => {
      const cursors: (string | undefined)[] = [];
      const { transport, emit } = mockTransport({
        async queryFresh(_path, input) {
          const cursor = (input as { cursor: number | null }).cursor ?? 0;
          return pageOk(cursor, cursor === 0 ? "e1:9" : "e1:3");
        },
        subscription(_path, _input, opts) {
          cursors.push(opts?.lastEventId);
          return { unsubscribe() {} };
        },
      });
      const { utils, qc, client } = setupFreshness<TestProcedures>(transport);
      const opts = listOptsFor(utils, { maxPages: 2 });
      await qc.fetchInfiniteQuery({ ...opts, pages: mode === "replace" ? 2 : 1 });
      const observer = new InfiniteQueryObserver(qc, { ...opts, enabled: false });
      const stop = observer.subscribe(() => {});
      if (mode === "append") await observer.fetchNextPage();
      const store = getFreshnessStore(qc, clientRuntime(client));
      const query = qc.getQueryCache().find({ queryKey: opts.queryKey })!;
      expect(store.getCommitted(query)).toMatchObject({ scope: "s1", rev: "e1:3" });
      const feed = attachChangeFeed(qc, utils.changes);
      expect(cursors).toEqual(["e1:3"]);
      emit({ type: "change", event: changeEv("e1:3", "e1:4", [], ["Todo"]) });
      expect(observer.getCurrentResult().data).toBeUndefined();
      feed.unsubscribe();
      stop();
    },
  );

  it("drops the old minimum when maxPages shifts the certified window and preserves staging across metadata-only setState", async () => {
    let didSetState = false;
    let onCursor2 = () => {};
    const { transport } = mockTransport({
      async queryFresh(_path, input) {
        const cursor = (input as { cursor: number | null }).cursor ?? 0;
        if (cursor === 2) onCursor2();
        return pageOk(cursor, `e1:${cursor + 1}`);
      },
    });
    const { utils, qc, client } = setupFreshness<TestProcedures>(transport);
    const opts = listOptsFor(utils, { maxPages: 2 });
    await qc.fetchInfiniteQuery({ ...opts, pages: 2 });
    const query = qc.getQueryCache().find({ queryKey: opts.queryKey })!;
    onCursor2 = () => {
      didSetState = true;
      query.setState({ isInvalidated: true });
    };
    const observer = new InfiniteQueryObserver(qc, opts);
    await observer.fetchNextPage();
    expect(didSetState).toBe(true);
    expect(getFreshnessStore(qc, clientRuntime(client)).reconnectAfterRev("s1")).toBe("e1:2");
  });

  it.each(["absent", "unversioned", "different scope", "different epoch"])(
    "leaves a mixed window uncertified when page metadata is %s without escalating unrelated scopes",
    async (mode) => {
      const { transport } = mockTransport({
        async queryFresh(path, input) {
          if (path.join(".") === "todos.count") {
            return freshOk({ total: 1 }, "e9:7", ["Todo"], "other-cnt", "other-scope");
          }
          const cursor = (input as { cursor: number | null }).cursor ?? 0;
          const data = { items: [cursor], nextCursor: cursor + 1 };
          if (!cursor) return freshOk(data, "e1:9", ["Todo"], "p0");
          if (mode === "absent") return { data };
          if (mode === "unversioned")
            return { data, fresh: { scope: "s1", tags: ["Todo"], etag: "p1" } };
          return freshOk(
            data,
            mode === "different epoch" ? "e2:3" : "e1:3",
            ["Todo"],
            "p1",
            mode === "different scope" ? "s2" : "s1",
          );
        },
      });
      const { utils, qc, client } = setupFreshness<TestProcedures>(transport);
      await qc.fetchQuery(utils.todos.count.queryOptions());
      const opts = listOptsFor(utils);
      await qc.fetchInfiniteQuery(opts);
      const observer = new InfiniteQueryObserver(qc, opts);
      await observer.fetchNextPage({ throwOnError: true });
      const query = qc.getQueryCache().find({ queryKey: opts.queryKey })!;
      const store = getFreshnessStore(qc, clientRuntime(client));
      expect(store.getCommitted(query).kind).toBe("hydrated");
      expect(store.reconnectAfterRev("s1")).toBe(mode === "different epoch" ? "e2:0" : "e1:0");
      expect(store.reconnectAfterRev("other-scope")).toBe("e9:7");
    },
  );

  it("does NOT poison page 0 ETag when a multi-page infinite refetch fails on page 1", async () => {
    let phase: "initial" | "fail-p1" | "recover" = "initial";
    const seenEtags: { cursor: number | null; etag?: string }[] = [];
    const { transport } = mockTransport({
      async queryFresh(_p, input, opts) {
        const cursor = (input as { cursor: number | null }).cursor;
        seenEtags.push({ cursor, etag: opts?.etag });
        if (phase === "initial") {
          return cursor === null
            ? freshOk({ items: [1, 2], nextCursor: 2 }, "e1:0", ["Todo"], "p0-v1")
            : freshOk({ items: [3, 4], nextCursor: null }, "e1:0", ["Todo"], "p1-v1");
        }
        if (phase === "fail-p1") {
          if (cursor === null)
            return freshOk({ items: [10, 20], nextCursor: 2 }, "e1:1", ["Todo"], "p0-v2");
          throw new RspcTransportError("page 1 transient network failure");
        }
        if (cursor === null) {
          return opts?.etag === "p0-v2"
            ? freshUnchanged("e1:1", ["Todo"], "p0-v2")
            : freshOk({ items: [10, 20], nextCursor: 2 }, "e1:1", ["Todo"], "p0-v2");
        }
        return freshOk({ items: [30, 40], nextCursor: null }, "e1:1", ["Todo"], "p1-v2");
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      queries: { retry: false },
    });
    const infOpts = listOptsFor(utils);
    const infObs = new InfiniteQueryObserver(qc, infOpts);
    const stop = infObs.subscribe(() => {});
    await infObs.refetch();
    await infObs.fetchNextPage();

    phase = "fail-p1";
    await infObs.refetch();
    expect(qc.getQueryData(infOpts.queryKey)?.pages[0]).toEqual({
      items: [1, 2],
      nextCursor: 2,
    });

    seenEtags.length = 0;
    phase = "recover";
    await infObs.refetch();
    expect(seenEtags[0]).toEqual({ cursor: null, etag: "p0-v1" });
    expect(qc.getQueryData(infOpts.queryKey)?.pages).toEqual([
      { items: [10, 20], nextCursor: 2 },
      { items: [30, 40], nextCursor: null },
    ]);
    stop();
  });

  it("preserves maxPages shifted infinite window [p1, p2] ETags and SFM start input/pageParams", async () => {
    let seenOffer: unknown;
    const { transport } = mockTransport({
      async queryFresh(_p, input) {
        const cursor = (input as { cursor: number | null }).cursor;
        if (cursor === null)
          return freshOk({ items: [1, 2], nextCursor: 2 }, "e1:0", ["Todo"], "etag-0");
        if (cursor === 2)
          return freshOk({ items: [3, 4], nextCursor: 4 }, "e1:0", ["Todo"], "etag-2");
        return freshOk({ items: [5, 6], nextCursor: null }, "e1:0", ["Todo"], "etag-4");
      },
      async mutation(_p, _i, opts) {
        seenOffer = opts?.refresh?.[0];
        return mutOk(changeEv("e1:0", "e1:1", ["Todo"]), [
          {
            index: 0,
            pages: [
              { unchanged: true, etag: "etag-2" },
              { data: { items: [50, 6], nextCursor: null }, etag: "etag-4-v2" },
            ],
            fresh: { scope: "s1", rev: "e1:1", tags: ["Todo"], etag: "combo" },
          },
        ]);
      },
    });
    const { utils, qc } = setupTodoSfm(transport, "list");
    const infOpts = listOptsFor(utils, { maxPages: 2 });
    const infObs = new InfiniteQueryObserver(qc, infOpts);
    const stop = infObs.subscribe(() => {});
    await infObs.refetch();
    await infObs.fetchNextPage();
    await infObs.fetchNextPage();
    const page1Ref = qc.getQueryData(infOpts.queryKey)!.pages[0];

    await new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(5);
    expect(seenOffer).toEqual({
      path: ["todos", "list"],
      input: { cursor: 2 },
      pages: 2,
      etags: ["etag-2", "etag-4"],
      tags: ["Todo"],
    });
    const updated = qc.getQueryData(infOpts.queryKey)!;
    expect(updated.pageParams).toEqual([2, 4]);
    expect(updated.pages[0]).toBe(page1Ref);
    expect(updated.pages[1]).toEqual({ items: [50, 6], nextCursor: null });
    stop();
  });

  it("adopts new server epoch on restart in 1 fetch and resyncs sibling queries in scope", async () => {
    let epoch = "e1";
    let todoFetches = 0;
    let countFetches = 0;
    const { transport } = mockTransport({
      async queryFresh(path) {
        if (path.join(".") === "todos.get") {
          todoFetches++;
          return freshOk(
            { id: 1, done: epoch === "e2" },
            `${epoch}:0`,
            ["Todo/Id/1"],
            `t-${epoch}`,
          );
        }
        countFetches++;
        return freshOk({ total: epoch === "e2" ? 9 : 1 }, `${epoch}:0`, ["Todo"], `c-${epoch}`);
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport);
    const todoOpts = utils.todos.get.queryOptions({ input: 1 });
    const countOpts = utils.todos.count.queryOptions();
    const stop = new QueryObserver(qc, countOpts).subscribe(() => {});
    await qc.fetchQuery(todoOpts);
    await qc.fetchQuery(countOpts);

    epoch = "e2";
    todoFetches = countFetches = 0;
    expect(await qc.fetchQuery({ ...todoOpts, staleTime: 0 })).toEqual({
      id: 1,
      done: true,
    });
    expect(todoFetches).toBe(1);
    await tick();
    expect(countFetches).toBe(1);
    expect(qc.getQueryData(countOpts.queryKey)).toEqual({ total: 9 });
    stop();
  });

  it("triggers resync when late attachChangeFeed receives ready ahead of loaded queries", async () => {
    let count = 1;
    const { transport, emit } = mockTransport({
      async queryFresh() {
        return freshOk({ total: count }, count === 1 ? "e1:0" : "e1:2", ["Todo"], `c-${count}`);
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport);
    const countOpts = utils.todos.count.queryOptions();
    const stop = new QueryObserver(qc, countOpts).subscribe(() => {});
    await qc.fetchQuery(countOpts);

    count = 3;
    const feed = attachChangeFeed(qc, utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:2" });
    await tick();
    expect(qc.getQueryData(countOpts.queryKey)).toEqual({ total: 3 });
    stop();
    feed.unsubscribe();
  });

  it("drains interleaved remote SSE change e1:1 before local mutation e1:2 without triggering a false scope resync", async () => {
    let resolveMut!: () => void;
    let secretFetches = 0;
    let todo1Fetches = 0;
    let todo2Fetches = 0;
    const { transport, emit } = mockTransport({
      async queryFresh(path, input) {
        if (path.join(".") === "todos.secret") {
          secretFetches++;
          return freshOk("untouched", "e1:0", ["Secret"], "sec");
        }
        const id = input as number;
        if (id === 1) todo1Fetches++;
        else todo2Fetches++;
        return freshOk(
          { id, done: true },
          "e1:2",
          [`Todo/Id/${id}`],
          `t-${id}-${todo1Fetches + todo2Fetches}`,
        );
      },
      async mutation() {
        await new Promise<void>((r) => {
          resolveMut = r;
        });
        return mutOk(changeEv("e1:1", "e1:2", ["Todo/Id/2"]));
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport);
    const feed = attachChangeFeed(qc, utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });

    const t1 = utils.todos.get.queryOptions({ input: 1 });
    const t2 = utils.todos.get.queryOptions({ input: 2 });
    const sec = utils.todos.secret.queryOptions();
    const stops = [
      new QueryObserver(qc, t1).subscribe(() => {}),
      new QueryObserver(qc, t2).subscribe(() => {}),
      new QueryObserver(qc, sec).subscribe(() => {}),
    ];
    await Promise.all([qc.fetchQuery(t1), qc.fetchQuery(t2), qc.fetchQuery(sec)]);
    secretFetches = todo1Fetches = todo2Fetches = 0;

    const mut = new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(2);
    await Promise.resolve();
    emit({ type: "change", event: changeEv("e1:0", "e1:1", ["Todo/Id/1"]) });
    emit({ type: "change", event: changeEv("e1:1", "e1:2", ["Todo/Id/2"]) });
    resolveMut();
    await mut;
    await tick();

    expect(todo1Fetches).toBe(1);
    expect(todo2Fetches).toBe(1);
    expect(secretFetches).toBe(0);
    for (const s of stops) s();
    feed.unsubscribe();
  });

  it("does NOT falsely restore ETag when optimistic rollback sets a distinct Map value", async () => {
    const seenEtags: (string | undefined)[] = [];
    const { transport } = mockTransport({
      async queryFresh(_p, _i, opts) {
        seenEtags.push(opts?.etag);
        return freshOk(new Map([["a", 1]]), "e1:0", ["Todo"], "map-etag");
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      queries: { staleTime: 0 },
    });
    const opts = utils.todos.count.queryOptions();
    await qc.fetchQuery(opts);
    qc.setQueryData(opts.queryKey, new Map([["a", 2]]) as never);
    qc.setQueryData(opts.queryKey, new Map([["a", 3]]) as never);
    await qc.fetchQuery(opts);
    expect(seenEtags).toEqual([undefined, undefined]);
  });

  it("does NOT swallow an earlier SSE eviction jumped over by a later local mutation", async () => {
    let revoked = false;
    const { transport, emit } = mockTransport({
      async queryFresh(path) {
        if (path.join(".") === "todos.secret") {
          if (revoked) throw new RspcTransportError("Forbidden", { status: 403 });
          return freshOk("secret-v1", "e1:0", ["Secret"], "sec-0");
        }
        return freshOk({ total: 1 }, "e1:0", ["Todo"], "c-0");
      },
      async mutation() {
        return mutOk(changeEv("e1:1", "e1:2", ["Todo/Id/1"]));
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      queries: { retry: false },
    });
    const feed = attachChangeFeed(qc, utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });

    const secOpts = utils.todos.secret.queryOptions();
    const secObs = new QueryObserver(qc, secOpts);
    const stop = secObs.subscribe(() => {});
    await qc.fetchQuery(secOpts);

    revoked = true;
    await new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(1);
    await tick(15);
    emit({ type: "change", event: changeEv("e1:0", "e1:1", [], ["Secret"]) });
    expect(secObs.getCurrentResult().data).toBeUndefined();
    await tick();
    expect(secObs.getCurrentResult().status).toBe("error");
    expect(secObs.getCurrentResult().data).toBeUndefined();
    stop();
    feed.unsubscribe();
  });

  it("applies scoped invalidations and evictions across queries with extra context like locale", async () => {
    type CtxProcs = {
      todos: {
        secret: {
          kind: "query";
          input: null;
          output: string;
          error: string;
          context: { auth: "secret"; locale: "public" };
        };
        revoke: {
          kind: "mutation";
          input: null;
          output: null;
          error: string;
          context: { auth: "secret" };
        };
      };
    };
    const { transport } = mockTransport({
      async queryFresh() {
        return freshOk("localized-secret", "e1:0", ["Secret"], "loc-1", "tenant:acme");
      },
      async mutation() {
        return mutOk(changeEv("e1:0", "e1:1", [], ["Secret"], "tenant:acme"));
      },
    });
    const { utils: root, qc } = setupFreshness<CtxProcs>(transport, {
      client: {
        context: {
          keys: { auth: { secret: true }, locale: { secret: false } },
          procedures: [
            [["todos", "secret"], { auth: true, locale: true }],
            [["todos", "revoke"], { auth: true }],
          ],
        },
      },
    });
    const utils = withContext(root, { auth: { id: "u1", value: () => "tok-1" }, locale: "fr" });
    const secOpts = utils.todos.secret.queryOptions();
    await qc.fetchQuery(secOpts);
    await new MutationObserver(qc, utils.todos.revoke.mutationOptions()).mutate();
    expect(qc.getQueryCache().find({ queryKey: secOpts.queryKey })).toBeUndefined();
  });

  it("preserves page 0 staged ETag and tags across TanStack automatic retries on page 1", async () => {
    let phase: "v1" | "v2-flaky" | "v1-again" = "v1";
    let page1FailedOnce = false;
    const seenEtags: { cursor: number | null; etag?: string }[] = [];
    const { transport } = mockTransport({
      async queryFresh(_p, input, opts) {
        const cursor = (input as { cursor: number | null }).cursor;
        seenEtags.push({ cursor, etag: opts?.etag });
        if (phase === "v1") {
          return cursor === null
            ? freshOk({ items: [1], nextCursor: 1 }, "e1:0", ["TagA"], "etag-A")
            : freshOk({ items: [2], nextCursor: null }, "e1:0", ["TagA"], "etag-p1");
        }
        if (phase === "v2-flaky") {
          if (cursor === null)
            return freshOk({ items: [10], nextCursor: 1 }, "e1:1", ["TagB"], "etag-B");
          if (!page1FailedOnce) {
            page1FailedOnce = true;
            throw new RspcTransportError("transient page 1 failure");
          }
          return freshOk({ items: [20], nextCursor: null }, "e1:1", ["TagB"], "etag-p1-v2");
        }
        if (cursor === null) {
          return opts?.etag === "etag-A"
            ? freshUnchanged("e1:2", ["TagA"], "etag-A")
            : freshOk({ items: [1], nextCursor: 1 }, "e1:2", ["TagA"], "etag-A");
        }
        return freshOk({ items: [2], nextCursor: null }, "e1:2", ["TagA"], "etag-p1");
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      queries: { retry: 1, retryDelay: 5 },
    });
    const infOpts = listOptsFor(utils);
    const infObs = new InfiniteQueryObserver(qc, infOpts);
    const stop = infObs.subscribe(() => {});
    await infObs.refetch();
    await infObs.fetchNextPage();

    phase = "v2-flaky";
    await infObs.refetch();
    expect(qc.getQueryData(infOpts.queryKey)?.pages[0]).toEqual({
      items: [10],
      nextCursor: 1,
    });

    seenEtags.length = 0;
    phase = "v1-again";
    await infObs.refetch();
    expect(seenEtags[0]).toEqual({ cursor: null, etag: "etag-B" });
    expect(qc.getQueryData(infOpts.queryKey)?.pages[0]).toEqual({
      items: [1],
      nextCursor: 1,
    });
    stop();
  });

  it("uses oldest cached query rev on late feed attach so writes between query A and query B are not missed", async () => {
    let receivedAfter: string | undefined;
    let todoDone = false;
    let todoFetches = 0;
    let countFetches = 0;
    const { transport, emit } = mockTransport({
      async queryFresh(path) {
        if (path.join(".") === "todos.get") {
          todoFetches++;
          return freshOk(
            { id: 1, done: todoDone },
            todoDone ? "e1:1" : "e1:0",
            ["Todo/Id/1"],
            `t-${todoDone}`,
          );
        }
        countFetches++;
        return freshOk({ total: 5 }, "e1:1", ["Todo"], "cnt-1");
      },
      subscription(_path, _input, opts) {
        receivedAfter = opts?.lastEventId;
        return { unsubscribe() {} };
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport);
    const todoOpts = utils.todos.get.queryOptions({ input: 1 });
    const countOpts = utils.todos.count.queryOptions();
    const stopA = new QueryObserver(qc, todoOpts).subscribe(() => {});
    const stopB = new QueryObserver(qc, countOpts).subscribe(() => {});

    await qc.fetchQuery(todoOpts);
    todoDone = true;
    await qc.fetchQuery(countOpts);

    const feed = attachChangeFeed(qc, utils.changes);
    expect(receivedAfter).toBe("e1:0");
    emit({ type: "ready", scope: "s1", rev: "e1:1" });
    await tick();
    expect(todoFetches).toBe(2);
    expect(qc.getQueryData(todoOpts.queryKey)).toEqual({ id: 1, done: true });
    expect(countFetches).toBe(1);
    stopA();
    stopB();
    feed.unsubscribe();
  });

  it("drops the certification of data that hydrate() or setState() replaced under a live query", async () => {
    const etags: (string | undefined)[] = [];
    const { transport } = mockTransport({
      async queryFresh(_path, _input, opts) {
        etags.push(opts?.etag);
        return opts?.etag === "v1"
          ? freshUnchanged("e1:1", ["Todo"], "v1")
          : freshOk({ total: 1 }, "e1:1", ["Todo"], "v1");
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, { queries: { staleTime: 0 } });
    const opts = utils.todos.count.queryOptions();
    const replaceWith = async (total: number) => {
      const server = new QueryClient();
      server.setQueryData(opts.queryKey, { total }, { updatedAt: Date.now() + 1 });
      hydrate(qc, dehydrate(server));
      expect(qc.getQueryData(opts.queryKey)).toEqual({ total });
      await tick(5);
    };
    await qc.fetchQuery(opts);

    // A navigation streams in newer data. The old ETag would certify it as "unchanged" forever.
    await replaceWith(2);
    expect(await qc.fetchQuery(opts)).toEqual({ total: 1 });
    expect(etags).toEqual([undefined, undefined]);

    // Equal data is what the ETag describes, wherever it came from.
    qc.getQueryCache()
      .find({ queryKey: opts.queryKey })!
      .setState({ data: { total: 1 } });
    await qc.fetchQuery(opts);
    expect(etags).toEqual([undefined, undefined, "v1"]);
  });

  it("preserves ETag and dynamic eviction tags when a refetch is cancelled during a manual edit and later rolled back", async () => {
    const etags: (string | undefined)[] = [];
    let holdSecond!: () => void;
    let calls = 0;
    const { transport, emit } = mockTransport({
      async queryFresh(_path, _input, opts) {
        calls++;
        etags.push(opts?.etag);
        if (calls === 2) {
          await new Promise<void>((resolve) => {
            holdSecond = resolve;
            opts?.signal?.addEventListener("abort", () => resolve(), { once: true });
          });
          throw opts?.signal?.reason ?? new Error("aborted");
        }
        return opts?.etag === "dyn-v1"
          ? freshUnchanged("e1:0", ["Static", "Dynamic/42"], "dyn-v1")
          : freshOk({ total: 1 }, "e1:0", ["Static", "Dynamic/42"], "dyn-v1");
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, { queries: { staleTime: 0 } });
    const opts = utils.todos.count.queryOptions();
    await qc.fetchQuery(opts);

    // Manual optimistic edit, start a refetch, then cancel + revert to the manual edit.
    qc.setQueryData(opts.queryKey, { total: 99 });
    const pendingRefetch = qc.fetchQuery(opts).catch(() => undefined);
    await tick(5);
    const query = qc.getQueryCache().find({ queryKey: opts.queryKey })!;
    await query.cancel({ revert: true });
    holdSecond?.();
    await pendingRefetch;
    expect(qc.getQueryData(opts.queryKey)).toEqual({ total: 99 });

    // Roll back to the certified server base: conditional ETag must survive.
    qc.setQueryData(opts.queryKey, { total: 1 });
    await qc.fetchQuery(opts);
    expect(etags).toEqual([undefined, undefined, "dyn-v1"]);

    // Dynamic eviction tag must also survive cancellation + rollback.
    const feed = attachChangeFeed(qc, utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });
    emit({
      type: "change",
      event: changeEv("e1:0", "e1:1", [], ["Dynamic/42"]),
    });
    await tick(15);
    expect(qc.getQueryCache().find({ queryKey: opts.queryKey })).toBeUndefined();
    feed.unsubscribe();
  });

  it("conservatively evicts SSR-hydrated queries whose dynamic-only tags are not yet in WeakMap metadata", async () => {
    const { transport, emit } = mockTransport({
      async queryFresh() {
        return freshOk("ssr-secret", "e1:0", ["DynamicSecret/42"], "ssr-1");
      },
    });
    const ssr = setupFreshness<TestProcedures>(transport);
    await ssr.qc.fetchQuery(ssr.utils.todos.secret.queryOptions());
    const dehydrated = dehydrate(ssr.qc);

    const browser = setupFreshness<TestProcedures>(transport);
    hydrate(browser.qc, dehydrated);
    const key = browser.utils.todos.secret.queryOptions().queryKey;
    expect(browser.qc.getQueryData(key)).toBe("ssr-secret");

    const feed = attachChangeFeed(browser.qc, browser.utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });
    emit({
      type: "change",
      event: changeEv("e1:0", "e1:1", [], ["DynamicSecret/42"]),
    });
    await tick(15);
    expect(browser.qc.getQueryCache().find({ queryKey: key })).toBeUndefined();
    feed.unsubscribe();
  });

  it("blocks committing revoked page 0 when an eviction arrives mid-fetch during a multi-page infinite query, and supports custom queryKeyHashFn", async () => {
    let resolvePage1!: (res: QueryResult) => void;
    const { transport, emit } = mockTransport({
      async queryFresh(_p, input) {
        if ((input as { cursor: number | null }).cursor === null) {
          return freshOk({ items: [1], nextCursor: 1 }, "e1:0", ["ProtectedPage"], "p0");
        }
        return new Promise<QueryResult>((r) => {
          resolvePage1 = r;
        });
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      queries: {
        retry: false,
        queryKeyHashFn: (key) => `custom:${JSON.stringify(key)}`,
      },
    });
    const feed = attachChangeFeed(qc, utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });

    const infOpts = listOptsFor(utils);
    const fetchRejected = (async () => {
      await expect(qc.fetchInfiniteQuery({ ...infOpts, pages: 2 })).rejects.toThrow();
    })();
    await tick(15);

    emit({
      type: "change",
      event: changeEv("e1:0", "e1:1", [], ["ProtectedPage"]),
    });
    await tick(15);
    resolvePage1(freshOk({ items: [2], nextCursor: null }, "e1:1", ["Public"], "p1"));

    await fetchRejected;
    expect(qc.getQueryData(infOpts.queryKey)).toBeUndefined();
    feed.unsubscribe();
  });

  it("ignores delayed retired-epoch ready and resync frames without resurrecting old epochs or exhausting retries", async () => {
    let phase: "e1" | "e2:0" | "e2:1" = "e1";
    let fetches = 0;
    const { transport, emit } = mockTransport({
      async queryFresh() {
        fetches++;
        if (phase === "e1") {
          return freshOk({ total: 1 }, "e1:0", ["Todo"], "et-e1");
        }
        if (phase === "e2:0") {
          return freshOk({ total: 2 }, "e2:0", ["Todo"], "et-e2-0");
        }
        return freshOk({ total: 3 }, "e2:1", ["Todo"], "et-e2-1");
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      queries: { staleTime: 0 },
    });
    const opts = utils.todos.count.queryOptions();

    // 1. Cache on e1:0, open feed (control frame delayed), then query advances scope to e2:0.
    expect(await qc.fetchQuery(opts)).toEqual({ total: 1 });
    const feed = attachChangeFeed(qc, utils.changes);
    phase = "e2:0";
    expect(await qc.fetchQuery(opts)).toEqual({ total: 2 });

    // 2. Delayed retired-epoch ready AND resync frames from e1 MUST be ignored (no epoch resurrection!).
    emit({ type: "ready", scope: "s1", rev: "e1:0" });
    emit({ type: "resync", scope: "s1", rev: "e1:0" });
    await tick(15);

    // 3. Subsequent e2:1 fetch succeeds on first attempt (would have exhausted 3 retries if e1 resurrected).
    fetches = 0;
    phase = "e2:1";
    expect(await qc.fetchQuery(opts)).toEqual({ total: 3 });
    expect(fetches).toBe(1);
    feed.unsubscribe();

    // 4. Cold-start handshake race: feed opens when scope is undefined, query gets e2:0 first,
    //    then delayed initial handshake `ready("s1", "e1:0")` arrives -> ignored by handshakeStartEpochGen!
    let coldPhase: "e2:0" | "e2:1" = "e2:0";
    let coldFetches = 0;
    const coldMock = mockTransport({
      async queryFresh() {
        coldFetches++;
        return coldPhase === "e2:0"
          ? freshOk({ total: 10 }, "e2:0", ["Todo"], "c-0")
          : freshOk({ total: 11 }, "e2:1", ["Todo"], "c-1");
      },
    });
    const cold = setupFreshness<TestProcedures>(coldMock.transport, {
      queries: { staleTime: 0 },
    });
    const coldOpts = cold.utils.todos.count.queryOptions();
    const coldFeed = attachChangeFeed(cold.qc, cold.utils.changes);
    expect(await cold.qc.fetchQuery(coldOpts)).toEqual({ total: 10 });
    coldMock.emit({ type: "ready", scope: "s1", rev: "e1:0" });
    await tick(15);
    coldFetches = 0;
    coldPhase = "e2:1";
    expect(await cold.qc.fetchQuery(coldOpts)).toEqual({ total: 11 });
    expect(coldFetches).toBe(1);
    coldFeed.unsubscribe();
  });

  it("does NOT clear cached data on 401 or 403 query errors (auth policy stays in userland)", async () => {
    let nextStatus: number | undefined;
    const { transport } = mockTransport({
      async queryFresh(path) {
        if (nextStatus !== undefined) {
          throw new RspcTransportError(`HTTP ${nextStatus}`, {
            status: nextStatus,
          });
        }
        if (path.join(".") === "todos.secret") {
          return freshOk("cached-secret", "e1:0", ["Secret"], "sec-0");
        }
        // Plain non-freshness query (no `fresh` field at all).
        return { data: { total: 42 } };
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      queries: { retry: false, staleTime: 0 },
    });

    const secretOpts = utils.todos.secret.queryOptions();
    const countOpts = utils.todos.count.queryOptions();
    expect(await qc.fetchQuery(secretOpts)).toBe("cached-secret");
    expect(await qc.fetchQuery(countOpts)).toEqual({ total: 42 });

    // Both 401 and 403 errors leave cached data untouched for freshness AND non-freshness queries.
    nextStatus = 403;
    await expect(qc.fetchQuery(secretOpts)).rejects.toBeInstanceOf(RspcTransportError);
    expect(qc.getQueryData(secretOpts.queryKey)).toBe("cached-secret");

    nextStatus = 401;
    await expect(qc.fetchQuery(countOpts)).rejects.toBeInstanceOf(RspcTransportError);
    expect(qc.getQueryData(countOpts.queryKey)).toEqual({ total: 42 });
  });

  it("recomputes gap-aware Last-Event-ID dynamically on reconnect and delivers HTTP errors to onError", async () => {
    const encoder = new TextEncoder();
    const feedRequests: { url: string; lastEventId: string | null }[] = [];
    let feedAttempt = 0;
    const seenErrors: RspcError<unknown, unknown>[] = [];

    const transport = httpTransport({
      url: "http://example.test/rpc",
      subscriptions: subscriptions(),
      fetch: async (url, init) => {
        if (url.includes("/changes")) {
          feedAttempt++;
          feedRequests.push({
            url,
            lastEventId: init?.headers?.get("last-event-id") ?? null,
          });
          if (feedAttempt === 1) {
            // Deliver ready(e1:0) then close cleanly so reconnect fires after local gap mutation.
            const stream = new ReadableStream({
              start(controller) {
                controller.enqueue(
                  encoder.encode(
                    `${feedSseFrame({ type: "ready", scope: "s1", rev: "e1:0" }, "e1:0")}data: {"type":"done"}\n\n`,
                  ),
                );
                controller.close();
              },
            });
            return new Response(stream, {
              status: 200,
              headers: { "content-type": "text/event-stream" },
            });
          }
          return new Response("forbidden", {
            status: 403,
            headers: { "content-type": "text/plain" },
          });
        }
        if (url.includes("todos.secret")) {
          return new Response(
            JSON.stringify({
              type: "ok",
              data: "classified",
              fresh: {
                scope: "s1",
                rev: "e1:0",
                tags: ["Secret"],
                etag: "sec-0",
              },
            }),
            { status: 200, headers: { "content-type": "application/json" } },
          );
        }
        // Local mutation jumps from e1:1 -> e1:2, opening gap (0, 1]!
        return new Response(
          JSON.stringify({
            type: "ok",
            data: null,
            change: {
              scope: "s1",
              from: "e1:1",
              rev: "e1:2",
              tags: ["Todo"],
              evict: [],
            },
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      },
    });

    const { utils, qc } = setupFreshness<TestProcedures>(transport);
    const secretOpts = utils.todos.secret.queryOptions();
    const stopSecret = new QueryObserver(qc, secretOpts).subscribe(() => {});
    await qc.fetchQuery(secretOpts);
    expect(qc.getQueryData(secretOpts.queryKey)).toBe("classified");

    const feed = attachChangeFeed(qc, utils.changes, {
      reconnect: (_attempt, err) => (err?.status === 403 ? false : 25),
      onError: (err) => seenErrors.push(err),
    });

    // Wait for attempt 1 ready(e1:0), then run a local mutation that creates gap (0, 1] before reconnect!
    await tick(10);
    const mut = new MutationObserver(qc, utils.todos.complete.mutationOptions());
    await mut.mutate(1);

    // Wait for reconnect attempt 2 -> MUST request gap-aware Last-Event-ID e1:0 (not e1:2!), then receive 403 via onError
    // without automatically wiping cached queries (userland decides what to do on 403).
    await tick(60);
    expect(feedRequests.length).toBe(2);
    expect(feedRequests[0]?.lastEventId).toBe("e1:0");
    expect(feedRequests[1]?.lastEventId).toBe("e1:0");
    expect(seenErrors.length).toBe(1);
    expect(seenErrors[0]?.status).toBe(403);
    expect(qc.getQueryData(secretOpts.queryKey)).toBe("classified");
    stopSecret();
    feed.unsubscribe();
  });
});

describe("zero-API SSR hydration soundness (plain TanStack dehydrate/hydrate)", () => {
  it("resyncs active SSR-hydrated query on ready when server mutated before browser attach", async () => {
    let version = 0;
    let serverFetches = 0;
    const { transport, emit } = mockTransport({
      async queryFresh() {
        serverFetches++;
        return freshOk({ total: version }, `e1:${version}`, ["DynamicCount/1"], `et-${version}`);
      },
    });

    const ssr = setupFreshness<TestProcedures>(transport);
    await ssr.qc.fetchQuery(ssr.utils.todos.count.queryOptions());
    const dehydrated = dehydrate(ssr.qc);
    ssr.qc.clear();

    // Mutate server before browser hydrates and attaches the change feed.
    version = 2;
    serverFetches = 0;
    const browser = setupFreshness<TestProcedures>(transport);
    hydrate(browser.qc, dehydrated);
    const opts = browser.utils.todos.count.queryOptions();
    const stop = new QueryObserver(browser.qc, opts).subscribe(() => {});
    expect(browser.qc.getQueryData(opts.queryKey)).toEqual({ total: 0 });

    const feed = attachChangeFeed(browser.qc, browser.utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:2" });
    await tick(25);
    expect(serverFetches).toBe(1);
    expect(browser.qc.getQueryData(opts.queryKey)).toEqual({ total: 2 });
    stop();
    feed.unsubscribe();
  });

  it("converges unchanged SSR-hydrated query on ready and subsequently uses X-Rspc-Etag unchanged fast path", async () => {
    const seenEtags: (string | undefined)[] = [];
    const { transport, emit } = mockTransport({
      async queryFresh(_p, _i, opts) {
        seenEtags.push(opts?.etag);
        return opts?.etag === "et-0"
          ? freshUnchanged("e1:0", ["DynamicCount/1"], "et-0")
          : freshOk({ total: 7 }, "e1:0", ["DynamicCount/1"], "et-0");
      },
    });

    const ssr = setupFreshness<TestProcedures>(transport);
    await ssr.qc.fetchQuery(ssr.utils.todos.count.queryOptions());
    const dehydrated = dehydrate(ssr.qc);
    ssr.qc.clear();
    seenEtags.length = 0;

    const browser = setupFreshness<TestProcedures>(transport);
    hydrate(browser.qc, dehydrated);
    const opts = browser.utils.todos.count.queryOptions();
    const stop = new QueryObserver(browser.qc, opts).subscribe(() => {});

    const feed = attachChangeFeed(browser.qc, browser.utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });
    await tick(25);
    // Conservative resync ran once without an ETag (freshness metadata wasn't hydrated), establishing et-0.
    expect(seenEtags).toEqual([undefined]);
    const refAfterSync = browser.qc.getQueryData(opts.queryKey);
    expect(refAfterSync).toEqual({ total: 7 });

    // Subsequent refetch sends restored et-0 and preserves exact object reference!
    const refAfterUnchanged = await browser.qc.fetchQuery({
      ...opts,
      staleTime: 0,
    });
    expect(seenEtags).toEqual([undefined, "et-0"]);
    expect(refAfterUnchanged).toBe(refAfterSync);
    stop();
    feed.unsubscribe();
  });

  it("removes inactive SSR-hydrated queries immediately on ready so stale unmounted SSR data never persists", async () => {
    let fetches = 0;
    const { transport, emit } = mockTransport({
      async queryFresh() {
        fetches++;
        return freshOk({ total: 1 }, "e1:0", ["Todo"], "et-0");
      },
    });
    const ssr = setupFreshness<TestProcedures>(transport);
    await ssr.qc.fetchQuery(ssr.utils.todos.count.queryOptions());
    const dehydrated = dehydrate(ssr.qc);
    ssr.qc.clear();
    fetches = 0;

    const browser = setupFreshness<TestProcedures>(transport);
    hydrate(browser.qc, dehydrated);
    const key = browser.utils.todos.count.queryOptions().queryKey;
    expect(browser.qc.getQueryData(key)).toEqual({ total: 1 });

    // No mounted observer on `count` -> `ready` drops the inactive hydrated entry without fetching!
    const feed = attachChangeFeed(browser.qc, browser.utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });
    await tick(20);
    expect(browser.qc.getQueryCache().find({ queryKey: key })).toBeUndefined();
    expect(fetches).toBe(0);
    feed.unsubscribe();
  });

  it("conservatively invalidates & evicts SSR-hydrated active queries when a change arrives BEFORE ready", async () => {
    let deleted = false;
    let count = 1;
    const { transport, emit } = mockTransport({
      async queryFresh(path) {
        if (path.join(".") === "todos.secret") {
          if (deleted) throw new RspcTransportError("gone", { status: 410 });
          return freshOk("ssr-notice", "e1:0", ["DynamicNotice/9"], "n-0");
        }
        return freshOk({ total: count }, "e1:1", ["DynamicCount/9"], `c-${count}`);
      },
    });

    const ssr = setupFreshness<TestProcedures>(transport);
    await ssr.qc.fetchQuery(ssr.utils.todos.count.queryOptions());
    await ssr.qc.fetchQuery(ssr.utils.todos.secret.queryOptions());
    const dehydrated = dehydrate(ssr.qc);
    ssr.qc.clear();

    const browser = setupFreshness<TestProcedures>(transport, {
      queries: { retry: false },
    });
    hydrate(browser.qc, dehydrated);
    const countOpts = browser.utils.todos.count.queryOptions();
    const noticeOpts = browser.utils.todos.secret.queryOptions();
    const countObs = new QueryObserver(browser.qc, countOpts);
    const noticeObs = new QueryObserver(browser.qc, noticeOpts);
    const stopCount = countObs.subscribe(() => {});
    const stopNotice = noticeObs.subscribe(() => {});

    const feed = attachChangeFeed(browser.qc, browser.utils.changes);
    // Deliver a change BEFORE ready! Hydrated queries have unknown dynamic tags, so both are conservatively updated/evicted.
    count = 2;
    deleted = true;
    emit({
      type: "change",
      event: changeEv("e1:0", "e1:1", ["DynamicCount/9"], ["DynamicNotice/9"]),
    });
    // Mounted notice observer clears hydrated data immediately on eviction!
    expect(noticeObs.getCurrentResult().data).toBeUndefined();
    await tick(25);
    expect(noticeObs.getCurrentResult().status).toBe("error");
    expect(noticeObs.getCurrentResult().data).toBeUndefined();
    expect(browser.qc.getQueryData(countOpts.queryKey)).toEqual({ total: 2 });

    stopCount();
    stopNotice();
    feed.unsubscribe();
  });

  it("resyncs SSR-hydrated 2-page infinite query on ready and restores per-page ETags for subsequent SFM", async () => {
    let page1Items = [3, 4];
    let seenOffer: unknown;
    const { transport, emit } = mockTransport({
      async queryFresh(_p, input) {
        const cursor = (input as { cursor: number | null }).cursor;
        return cursor === null
          ? freshOk({ items: [1, 2], nextCursor: 2 }, "e1:1", ["Todo"], "p0-v1")
          : freshOk(
              { items: [...page1Items], nextCursor: null },
              "e1:1",
              ["Todo"],
              `p1-${page1Items.join(",")}`,
            );
      },
      async mutation(_p, _i, opts) {
        seenOffer = opts?.refresh?.[0];
        page1Items = [30, 4];
        return mutOk(changeEv("e1:1", "e1:2", ["Todo"]), [
          {
            index: 0,
            pages: [
              { unchanged: true, etag: "p0-v1" },
              {
                data: { items: [30, 4], nextCursor: null },
                etag: "p1-30,4",
              },
            ],
            fresh: { scope: "s1", rev: "e1:2", tags: ["Todo"], etag: "combo" },
          },
        ]);
      },
    });

    const ssr = setupTodoSfm(transport, "list");
    const ssrInfOpts = listOptsFor(ssr.utils);
    const ssrInfObs = new InfiniteQueryObserver(ssr.qc, ssrInfOpts);
    const stopSsr = ssrInfObs.subscribe(() => {});
    await ssrInfObs.refetch();
    await ssrInfObs.fetchNextPage();
    stopSsr();
    const dehydrated = dehydrate(ssr.qc);
    ssr.qc.clear();

    // Server mutates page 1 before browser hydrates!
    page1Items = [3, 4, 5];
    const browser = setupTodoSfm(transport, "list");
    hydrate(browser.qc, dehydrated);
    const infOpts = listOptsFor(browser.utils);
    const infObs = new InfiniteQueryObserver(browser.qc, infOpts);
    const stop = infObs.subscribe(() => {});
    expect(browser.qc.getQueryData(infOpts.queryKey)?.pages[1]?.items).toEqual([3, 4]);

    const feed = attachChangeFeed(browser.qc, browser.utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:1" });
    await tick(30);
    expect(browser.qc.getQueryData(infOpts.queryKey)?.pages[1]?.items).toEqual([3, 4, 5]);
    const page0Ref = browser.qc.getQueryData(infOpts.queryKey)!.pages[0];

    // Subsequent mutation uses restored per-page ETags for 1-RTT infinite SFM!
    await new MutationObserver(browser.qc, browser.utils.todos.complete.mutationOptions()).mutate(
      3,
    );
    expect(seenOffer).toMatchObject({
      path: ["todos", "list"],
      pages: 2,
      etags: ["p0-v1", "p1-3,4,5"],
    });
    expect(browser.qc.getQueryData(infOpts.queryKey)!.pages[0]).toBe(page0Ref);
    expect(browser.qc.getQueryData(infOpts.queryKey)!.pages[1]?.items).toEqual([30, 4]);
    stop();
    feed.unsubscribe();
  });

  it("handles local mutation before attachChangeFeed on SSR-hydrated queries", async () => {
    let total = 10;
    const { transport } = mockTransport({
      async queryFresh() {
        return freshOk({ total }, `e1:${total - 10}`, ["DynamicCount"], `c-${total}`);
      },
      async mutation() {
        total = 11;
        return mutOk(changeEv("e1:0", "e1:1", ["DynamicCount"]));
      },
    });

    const ssr = setupFreshness<TestProcedures>(transport);
    await ssr.qc.fetchQuery(ssr.utils.todos.count.queryOptions());
    const dehydrated = dehydrate(ssr.qc);
    ssr.qc.clear();

    const browser = setupFreshness<TestProcedures>(transport);
    hydrate(browser.qc, dehydrated);
    const opts = browser.utils.todos.count.queryOptions();
    const stop = new QueryObserver(browser.qc, opts).subscribe(() => {});
    expect(browser.qc.getQueryData(opts.queryKey)).toEqual({ total: 10 });

    // Local mutation fires BEFORE any change feed is attached -> conservatively invalidates hydrated query!
    await new MutationObserver(browser.qc, browser.utils.todos.complete.mutationOptions()).mutate(
      1,
    );
    await tick(25);
    expect(browser.qc.getQueryData(opts.queryKey)).toEqual({ total: 11 });
    stop();
  });

  it("cancels in-flight refetch on SSR-hydrated query when eviction arrives mid-flight", async () => {
    let resolveRefetch!: (res: QueryResult) => void;
    let phase: "ssr" | "slow" | "gone" = "ssr";
    const { transport, emit } = mockTransport({
      async queryFresh() {
        if (phase === "ssr") {
          return freshOk("ssr-val", "e1:0", ["DynamicItem"], "v0");
        }
        if (phase === "slow") {
          phase = "gone";
          return new Promise<QueryResult>((r) => {
            resolveRefetch = r;
          });
        }
        throw new RspcTransportError("gone", { status: 410 });
      },
    });

    const ssr = setupFreshness<TestProcedures>(transport);
    await ssr.qc.fetchQuery(ssr.utils.todos.secret.queryOptions());
    const dehydrated = dehydrate(ssr.qc);
    ssr.qc.clear();

    const browser = setupFreshness<TestProcedures>(transport, {
      queries: { retry: false },
    });
    hydrate(browser.qc, dehydrated);
    const opts = browser.utils.todos.secret.queryOptions();
    const obs = new QueryObserver(browser.qc, opts);
    const stop = obs.subscribe(() => {});

    phase = "slow";
    const feed = attachChangeFeed(browser.qc, browser.utils.changes);
    // `ready` triggers conservative resync refetch (which is held in-flight).
    emit({ type: "ready", scope: "s1", rev: "e1:0" });
    await tick(10);
    // Eviction arrives while that refetch is still in flight!
    emit({
      type: "change",
      event: changeEv("e1:0", "e1:1", [], ["DynamicItem"]),
    });
    resolveRefetch(freshOk("stale-pre-evict", "e1:0", ["DynamicItem"], "v0"));
    await tick(25);
    expect(obs.getCurrentResult().status).toBe("error");
    expect(obs.getCurrentResult().data).toBeUndefined();
    stop();
    feed.unsubscribe();
  });

  it("reconciles cache from err.change when a committed mutation fails with domain or framework error", async () => {
    let total = 1;
    let rev = "e1:0";
    let failKind: "domain" | "framework" = "domain";
    const { transport } = mockTransport({
      async queryFresh() {
        return freshOk({ total }, rev, ["Todo"], `cnt-${total}`);
      },
      async mutation() {
        total++;
        const from = rev;
        rev = `e1:${total - 1}`;
        const committed = changeEv(from, rev, ["Todo"]);
        if (failKind === "domain") {
          throw new RspcDomainError("post-commit error", 422, committed);
        }
        throw new RspcFrameworkError("Internal", "response limit exceeded", 500, committed);
      },
    });
    const { utils, qc } = setupFreshness<TestProcedures>(transport, {
      client: {
        freshness: {
          queries: [{ path: ["todos", "count"], reads: ["Todo"] }],
        },
      },
    });
    const qOpts = utils.todos.count.queryOptions();
    const obs = new QueryObserver(qc, qOpts);
    const stop = obs.subscribe(() => {});
    await qc.fetchQuery(qOpts);
    expect(qc.getQueryData(qOpts.queryKey)).toEqual({ total: 1 });

    await expect(
      new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(1),
    ).rejects.toBeInstanceOf(RspcDomainError);
    await tick(20);
    expect(qc.getQueryData(qOpts.queryKey)).toEqual({ total: 2 });

    failKind = "framework";
    await expect(
      new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(2),
    ).rejects.toBeInstanceOf(RspcFrameworkError);
    await tick(20);
    expect(qc.getQueryData(qOpts.queryKey)).toEqual({ total: 3 });
    stop();
  });

  it("rejects stale or unversioned SFM refresh slots on versioned mutations and falls back to refetch", async () => {
    let fetches = 0;
    let total = 1;
    let slotMode: "stale" | "unversioned" = "stale";
    const { transport } = mockTransport({
      async queryFresh() {
        fetches++;
        return freshOk({ total }, `e1:${total - 1}`, ["Todo"], `cnt-${total}`);
      },
      async mutation() {
        total++;
        const nextRev = `e1:${total - 1}`;
        const prevRev = `e1:${total - 2}`;
        return mutOk(changeEv(prevRev, nextRev, ["Todo"]), [
          {
            index: 0,
            data: { total: 999 },
            fresh:
              slotMode === "stale"
                ? { scope: "s1", rev: prevRev, tags: ["Todo"], etag: "stale-slot" }
                : { scope: "s1", tags: ["Todo"], etag: "unversioned-slot" },
          },
        ]);
      },
    });
    const { utils, qc } = setupTodoSfm(transport, "count");
    const qOpts = utils.todos.count.queryOptions();
    const stop = new QueryObserver(qc, qOpts).subscribe(() => {});
    await qc.fetchQuery(qOpts);
    expect(fetches).toBe(1);

    await new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(1);
    await tick(20);
    expect(fetches).toBe(2);
    expect(qc.getQueryData(qOpts.queryKey)).toEqual({ total: 2 });

    slotMode = "unversioned";
    await new MutationObserver(qc, utils.todos.complete.mutationOptions()).mutate(2);
    await tick(20);
    expect(fetches).toBe(3);
    expect(qc.getQueryData(qOpts.queryKey)).toEqual({ total: 3 });
    stop();
  });

  it("recovers context-compatibly on lost ack in freshness mode and preserves committed evictions across output-codec errors", async () => {
    type AuthProc<K> = {
      kind: K;
      input: null;
      output: string;
      error: { code: "Bad" };
      context: { auth: "secret" };
    };
    type P = {
      secret: AuthProc<"query">;
      update: AuthProc<"mutation">;
      noop: AuthProc<"mutation">;
    };
    const json = (body: unknown, status = 200) =>
      new Response(JSON.stringify(body), {
        status,
        headers: { "Content-Type": "application/json" },
      });
    let aliceSecret = "v1";
    let mutMode: "drop" | "422" | "codec-evict" = "drop";
    const getLog: string[] = [];
    const codecs = { update: { output: u64 } };
    const root = createClient<P, typeof codecs>({
      codecs,
      context: {
        keys: { auth: { secret: true, http: "authorization" } },
        procedures: ["secret", "update", "noop"].map((k) => [[k], { auth: true }]),
      },
      features: { freshness: true },
      singleFlight: {
        queries: [["secret"]],
        mutations: [["update"]],
        nonInvalidatingMutations: [["noop"]],
      },
      freshness: { queries: [{ path: ["secret"], reads: ["Secret"] }] },
      transport: httpTransport({
        url: "http://test/rpc",
        async fetch(url, init) {
          const who = new Headers(init?.headers).get("authorization") ?? "";
          if (url.includes("/secret")) {
            getLog.push(who);
            return who === "alice" && aliceSecret === "revoked"
              ? json({ type: "error", error: { code: "Bad" } }, 422)
              : json({
                  type: "ok",
                  data: who === "alice" ? aliceSecret : "bob-v1",
                  fresh: {
                    scope: who,
                    rev: "e1:1",
                    tags: ["Secret"],
                    etag: `${who}-${aliceSecret}`,
                  },
                });
          }
          if (mutMode === "drop") {
            aliceSecret = "v2";
            throw new TypeError("dropped after commit");
          }
          if (mutMode === "422") return json({ type: "error", error: { code: "Bad" } }, 422);
          aliceSecret = "revoked";
          return json({
            type: "ok",
            data: "bad-u64",
            change: { scope: "alice", from: "e1:1", rev: "e1:2", tags: [], evict: ["Secret"] },
          });
        },
      }),
    });
    const mkApi = (id: string) =>
      createTanstackQueryUtils(withContext(root, { auth: { id, value: () => id } }), {
        freshness: freshness({ singleFlight: true }),
      });
    const [aliceApi, bobApi] = [mkApi("alice"), mkApi("bob")];
    const qc = new QueryClient({
      defaultOptions: { queries: { staleTime: Infinity, retry: false } },
    });
    const [aOpts, bOpts] = [aliceApi.secret.queryOptions(), bobApi.secret.queryOptions()];
    const aObs = new QueryObserver(qc, aOpts);
    const stops = [aObs.subscribe(() => {}), new QueryObserver(qc, bOpts).subscribe(() => {})];
    try {
      await Promise.all([qc.fetchQuery(aOpts), qc.fetchQuery(bOpts)]);
      const runUpdate = () => new MutationObserver(qc, aliceApi.update.mutationOptions()).mutate();

      getLog.length = 0;
      mutMode = "drop";
      await expect(runUpdate()).rejects.toBeInstanceOf(RspcTransportError);
      expect([getLog, qc.getQueryData(aOpts.queryKey), qc.getQueryData(bOpts.queryKey)]).toEqual([
        ["alice"],
        "v2",
        "bob-v1",
      ]);

      getLog.length = 0;
      mutMode = "422";
      await expect(runUpdate()).rejects.toBeInstanceOf(RspcDomainError);
      mutMode = "drop";
      await expect(
        new MutationObserver(qc, aliceApi.noop.mutationOptions()).mutate(),
      ).rejects.toBeInstanceOf(RspcTransportError);
      expect(getLog).toEqual([]);

      mutMode = "codec-evict";
      await expect(runUpdate()).rejects.toBeInstanceOf(RspcTransportError);
      expect([
        qc.getQueryData(aOpts.queryKey),
        aObs.getCurrentResult().data,
        qc.getQueryData(bOpts.queryKey),
      ]).toEqual([undefined, undefined, "bob-v1"]);
    } finally {
      for (const stop of stops) stop();
      qc.clear();
    }
  });

  it("prevents retired-epoch local receipts from rolling back scope, reconciles unscoped deferred overflow, and isolates custom queryKeyHashFn validators", async () => {
    // 1. Reducer: late local receipt dispatched before ready(e2:1) never rolls scope back to e1.
    const c = reduceScope(EMPTY_SCOPE_MACHINE, 0, {
      kind: "feed-connect",
      connId: 1,
      attempt: 0,
      after: undefined,
      handshakeStartEpochGen: 0,
    });
    const r = reduceScope(c.nextMachine, c.nextEpochGen, {
      kind: "ready",
      connId: 1,
      scope: "s1",
      rev: "e2:1",
      cachedMinSeq: undefined,
      hasHydratedQueries: false,
    });
    const late = reduceScope(r.nextMachine, r.nextEpochGen, {
      kind: "change",
      connId: undefined,
      scope: "s1",
      change: changeEv("e1:41", "e1:42", ["Todo"], ["Secret"]),
      origin: { kind: "local", epochGen: 0 },
      cachedMinSeq: undefined,
      hasHydratedQueries: false,
    });
    expect(late.nextMachine.phase?.epoch).toBe("e2");
    expect(late.effects.map((e) => e.kind)).toEqual(["evict", "invalidate-tags"]);

    // 2. Unscoped deferred overflow (130 events during local write) reconciles via wildcard.
    const gate = Promise.withResolvers<void>();
    let fetches = 0;
    const { transport: ovTransport, emit } = mockTransport({
      async queryFresh() {
        fetches++;
        return { data: { total: fetches }, fresh: { tags: ["Todo"], etag: `c-${fetches}` } };
      },
      async mutation() {
        await gate.promise;
        return mutOk();
      },
    });
    const { utils: ovUtils, qc: ovQc } = setupFreshness<TestProcedures>(ovTransport, {
      client: { freshness: { queries: [{ path: ["todos", "count"], reads: ["Todo"] }] } },
    });
    const feed = attachChangeFeed(ovQc, ovUtils.changes);
    const countOpts = ovUtils.todos.count.queryOptions();
    const stop = new QueryObserver(ovQc, countOpts).subscribe(() => {});
    try {
      await ovQc.fetchQuery(countOpts);
      const pendingWrite = new MutationObserver(
        ovQc,
        ovUtils.todos.complete.mutationOptions(),
      ).mutate(1);
      await tick(5);
      for (let i = 0; i < 130; i++) emit({ type: "change", event: { tags: ["Todo"], evict: [] } });
      gate.resolve();
      await pendingWrite;
      await tick(25);
      expect(fetches).toBe(2);
    } finally {
      stop();
      feed.unsubscribe();
      ovQc.clear();
    }

    // 3. Custom queryKeyHashFn: distinct, sequential-shared, and concurrent-shared keys isolate validators and never retain stale ETags/tags.
    for (const shared of [false, true]) {
      const sent: (string | undefined)[] = [];
      let rev = 1;
      let holdNext = false;
      const gates: Array<PromiseWithResolvers<void>> = [];
      let evictOnNext = false;
      const { transport, emit: emitCustom } = mockTransport({
        async queryFresh(_path, _input, o?: FreshQueryOptions) {
          sent.push(o?.etag);
          if (holdNext) {
            const g = Promise.withResolvers<void>();
            gates.push(g);
            await g.promise;
          }
          if (o?.etag) return freshUnchanged(`e1:${rev}`, ["Todo/Id/42"], o.etag);
          const n = sent.length;
          return freshOk(
            { id: 42, done: n > 2 },
            `e1:${rev}`,
            evictOnNext ? ["Secret/42"] : ["Todo/Id/42"],
            `etag-${n}`,
          );
        },
      });
      const { utils } = setupFreshness<TestProcedures>(transport, {
        client: { freshness: { queries: [{ path: ["todos", "get"], reads: ["Todo"] }] } },
      });
      const customQc = new QueryClient({ defaultOptions: { queries: { staleTime: 0 } } });
      const customFeed = attachChangeFeed(customQc, utils.changes);
      try {
        const base = utils.todos.get.queryOptions({ input: 42 });
        const sibling = shared ? base : utils.todos.get.queryOptions({ input: 42 });
        const a = { ...base, queryKeyHashFn: (k: readonly unknown[]) => `t7|${JSON.stringify(k)}` };
        const b = {
          ...sibling,
          queryKeyHashFn: (k: readonly unknown[]) => `t8|${JSON.stringify(k)}`,
        };
        const first = await customQc.fetchQuery(a);
        const second = await customQc.fetchQuery(b);
        const again = await customQc.fetchQuery(a);
        expect(sent).toEqual([undefined, undefined, "etag-1"]);
        expect(second).not.toBe(first);
        expect(again).toBe(first);

        if (shared) {
          // Concurrent refetch of shared-key siblings must drop old ETag and widen tags for eviction.
          holdNext = true;
          evictOnNext = true;
          rev = 2;
          const pA = customQc.fetchQuery(a);
          const pB = customQc.fetchQuery(b);
          await vi.waitFor(() => expect(gates.length).toBe(2));
          for (const g of gates) g.resolve();
          await Promise.all([pA, pB]);
          holdNext = false;

          // Remove sibling B and refetch A: A must NOT send stale `etag-1`.
          customQc
            .getQueryCache()
            .remove(customQc.getQueryCache().get(b.queryKeyHashFn(b.queryKey))!);
          sent.length = 0;
          const afterRemove = await customQc.fetchQuery(a);
          expect(sent).toEqual([undefined]);
          expect(afterRemove).not.toBe(first);

          // Concurrent shared-key fetch again, followed by eviction on dynamic tag `Secret/42`.
          holdNext = true;
          gates.length = 0;
          const pA2 = customQc.fetchQuery(a);
          const pB2 = customQc.fetchQuery(b);
          await vi.waitFor(() => expect(gates.length).toBe(2));
          for (const g of gates) g.resolve();
          await Promise.all([pA2, pB2]);
          holdNext = false;

          emitCustom({ type: "ready", scope: "s1", rev: "e1:2" });
          await tick(5);
          emitCustom({
            type: "change",
            event: changeEv("e1:2", "e1:3", [], ["Secret/42"]),
          });
          await tick(10);
          expect(customQc.getQueryCache().get(a.queryKeyHashFn(a.queryKey))).toBeUndefined();

          // Partial fetchNextPage() on an ambiguous shared-key infinite query must keep wildcard eviction coverage for page 0.
          let holdInf = true;
          const infGates: Array<PromiseWithResolvers<void>> = [];
          const { transport: infTransport, emit: emitInf } = mockTransport({
            async queryFresh(_p, input) {
              const cursor = (input as { cursor: number | null }).cursor;
              if (holdInf) {
                const g = Promise.withResolvers<void>();
                infGates.push(g);
                await g.promise;
              }
              return freshOk(
                {
                  items: [cursor ? 2 : 1],
                  nextCursor: cursor ? null : 2,
                },
                "e1:1",
                cursor ? ["Todo/Page2"] : ["Secret/42"],
                cursor ? "et-p2" : "et-p1",
              );
            },
          });
          const { utils: infUtils } = setupFreshness<TestProcedures>(infTransport, {
            client: { freshness: { queries: [{ path: ["todos", "list"], reads: ["Todo"] }] } },
          });
          const infQc = new QueryClient({ defaultOptions: { queries: { staleTime: 0 } } });
          const infFeed = attachChangeFeed(infQc, infUtils.changes);
          try {
            const baseInf = infUtils.todos.list.infiniteQueryOptions({
              input: (cursor) => ({ cursor }),
              initialPageParam: null as number | null,
              getNextPageParam: (last) => last.nextCursor,
            });
            const infA = {
              ...baseInf,
              queryKeyHashFn: (k: readonly unknown[]) => `ia|${JSON.stringify(k)}`,
            };
            const infB = {
              ...baseInf,
              queryKeyHashFn: (k: readonly unknown[]) => `ib|${JSON.stringify(k)}`,
            };
            const p0A = infQc.fetchInfiniteQuery(infA);
            const p0B = infQc.fetchInfiniteQuery(infB);
            await vi.waitFor(() => expect(infGates.length).toBe(2));
            for (const g of infGates) g.resolve();
            await Promise.all([p0A, p0B]);
            holdInf = false;

            const infObs = new InfiniteQueryObserver(infQc, infA);
            const stopInf = infObs.subscribe(() => {});
            await infObs.fetchNextPage();
            emitInf({ type: "ready", scope: "s1", rev: "e1:1" });
            await tick(5);
            emitInf({ type: "change", event: changeEv("e1:1", "e1:2", [], ["Secret/42"]) });
            await tick(10);
            expect(infObs.getCurrentResult().data).toBeUndefined();
            stopInf();
          } finally {
            infFeed.unsubscribe();
            infQc.clear();
          }
        }
      } finally {
        customFeed.unsubscribe();
        customQc.clear();
      }
    }

    // 4. Stale retired-epoch inline SFM slot cannot overwrite an unversioned-fresh query or roll scope back from e2 to e1.
    const mutGate = Promise.withResolvers<void>();
    let getCalls = 0;
    const { transport: sfTransport, emit: emitSf } = mockTransport({
      async queryFresh() {
        getCalls++;
        return getCalls === 1
          ? { data: { id: 1, done: false }, fresh: { tags: ["Todo"], etag: "old" } }
          : freshOk({ id: 1, done: true }, "e2:2", ["Todo"], "et-e2");
      },
      async mutation() {
        await mutGate.promise;
        return mutOk(changeEv("e1:41", "e1:42", ["Todo"]), [
          {
            index: 0,
            data: { id: 1, done: false },
            fresh: { scope: "s1", rev: "e1:42", tags: ["Todo"], etag: "et-e1" },
          },
        ]);
      },
    });
    const sf = setupTodoSfm(sfTransport, "get");
    const sfFeed = attachChangeFeed(sf.qc, sf.utils.changes);
    const sfOpts = sf.utils.todos.get.queryOptions({ input: 1 });
    const stopSf = new QueryObserver(sf.qc, sfOpts).subscribe(() => {});
    try {
      await sf.qc.fetchQuery(sfOpts);
      const pendingMut = new MutationObserver(
        sf.qc,
        sf.utils.todos.complete.mutationOptions(),
      ).mutate(1);
      await tick(5);
      emitSf({ type: "ready", scope: "s1", rev: "e2:1" });
      await tick(5);
      expect(getCalls).toBe(1);
      mutGate.resolve();
      await pendingMut;
      expect(sf.qc.getQueryData(sfOpts.queryKey)).toEqual({ id: 1, done: true });
      expect(getCalls).toBe(2);
    } finally {
      stopSf();
      sfFeed.unsubscribe();
      sf.qc.clear();
    }

    // 5. No-op fetchNextPage() when hasNextPage === false must preserve dynamic tags for eviction (even with structuralSharing: false).
    for (const structuralSharing of [true, false]) {
      const { transport: noopTransport, emit: emitNoop } = mockTransport({
        async queryFresh() {
          return freshOk({ items: [1], nextCursor: null }, "e1:1", ["Secret/42"], "et-noop");
        },
      });
      const noop = setupFreshness<TestProcedures>(noopTransport, {
        client: { freshness: { queries: [{ path: ["todos", "list"], reads: ["Todo"] }] } },
      });
      const noopFeed = attachChangeFeed(noop.qc, noop.utils.changes);
      const noopOpts = noop.utils.todos.list.infiniteQueryOptions({
        input: (cursor) => ({ cursor }),
        initialPageParam: null as number | null,
        getNextPageParam: (last) => last.nextCursor,
        structuralSharing,
      });
      const noopObs = new InfiniteQueryObserver(noop.qc, noopOpts);
      const stopNoop = noopObs.subscribe(() => {});
      try {
        await noop.qc.fetchInfiniteQuery(noopOpts);
        emitNoop({ type: "ready", scope: "s1", rev: "e1:1" });
        await tick(5);
        await noopObs.fetchNextPage();
        emitNoop({ type: "change", event: changeEv("e1:1", "e1:2", [], ["Secret/42"]) });
        await tick(10);
        expect(noopObs.getCurrentResult().data).toBeUndefined();
      } finally {
        stopNoop();
        noopFeed.unsubscribe();
        noop.qc.clear();
      }
    }

    // 6. Cross-scope stateless SFM slot rejection: a mutation in scope `user:7` must not
    // apply an inline refresh slot carrying a different scope (`org:acme`), falling back to refetch.
    let statGets = 0;
    const { transport: statTransport } = mockTransport({
      async queryFresh() {
        statGets++;
        return {
          data: { id: 1, done: statGets > 1 },
          fresh: { scope: "user:7", tags: ["Todo"], etag: `et-${statGets}` },
        };
      },
      async mutation() {
        return mutOk({ scope: "user:7", tags: ["Todo"], evict: [] }, [
          {
            index: 0,
            data: { id: 1, done: true },
            fresh: { scope: "org:acme", tags: ["Todo"], etag: "et-wrong-scope" },
          },
        ]);
      },
    });
    const stat = setupTodoSfm(statTransport, "get");
    const statOpts = stat.utils.todos.get.queryOptions({ input: 1 });
    const stopStat = new QueryObserver(stat.qc, statOpts).subscribe(() => {});
    try {
      await stat.qc.fetchQuery(statOpts);
      expect(statGets).toBe(1);
      await new MutationObserver(stat.qc, stat.utils.todos.complete.mutationOptions()).mutate(1);
      // Cross-scope inline slot rejected -> fell back to refetching `user:7` query!
      expect(statGets).toBe(2);
      expect(stat.qc.getQueryData(statOpts.queryKey)).toEqual({ id: 1, done: true });
    } finally {
      stopStat();
      stat.qc.clear();
    }

    // 7. Dual-feed procedure-path identity: two in-router change_feed() procedures with
    // identical context IDs must remember independent scopes on reconnect without overwriting each other.
    const reconnectAfters: Record<string, (string | undefined)[]> = {
      "user.changes": [],
      "org.changes": [],
    };
    const handlersByPath: Record<
      string,
      {
        onData?: (ev: ChangeFeedEvent) => void;
      }
    > = {};
    const dualTransport: SubscriptionCapableTransport = {
      async query() {
        return {};
      },
      async mutation() {
        return { data: {}, refreshed: [] };
      },
      subscription(path, _input, opts) {
        const key = path.join(".");
        reconnectAfters[key]?.push(opts?.lastEventId);
        handlersByPath[key] = {
          onData: opts?.onData,
        };
        return { unsubscribe() {} };
      },
    };
    const dual = setupFreshness<TestProcedures>(dualTransport);
    const userFeed = attachChangeFeed(dual.qc, dual.utils.user.changes);
    const orgFeed = attachChangeFeed(dual.qc, dual.utils.org.changes);
    try {
      handlersByPath["user.changes"]?.onData?.({ type: "ready", scope: "user:7", rev: "eu:1" });
      handlersByPath["org.changes"]?.onData?.({ type: "ready", scope: "org:acme", rev: "eo:5" });
      handlersByPath["user.changes"]?.onData?.({
        type: "change",
        event: { scope: "user:7", from: "eu:1", rev: "eu:2", tags: ["Todo"], evict: [] },
      });
      handlersByPath["org.changes"]?.onData?.({
        type: "change",
        event: { scope: "org:acme", from: "eo:5", rev: "eo:6", tags: ["Todo"], evict: [] },
      });
      await tick(10);
      userFeed.reconnect();
      orgFeed.reconnect();
      expect(reconnectAfters["user.changes"]).toEqual([undefined, "eu:2"]);
      expect(reconnectAfters["org.changes"]).toEqual([undefined, "eo:6"]);
    } finally {
      userFeed.unsubscribe();
      orgFeed.unsubscribe();
      dual.qc.clear();
    }

    // 8. Default reconnect policy: retries 401 once when dynamic auth exists, reconnects on
    //    Unavailable shutdown frames, and stops immediately on terminal 403.
    let authCalls = 0;
    const seenAuthHeaders: (string | null)[] = [];
    let attemptIndex = 0;
    const encoder = new TextEncoder();
    type AuthFeedProcs = {
      changes: ChangeFeedTestProcedure & {
        context: { auth: "secret" };
      };
    };
    const authClient = createClient<AuthFeedProcs>({
      context: {
        keys: { auth: { secret: true, http: "authorization" } },
        procedures: [[["changes"], { auth: true }]],
      },
      transport: httpTransport({
        url: "http://example.test/rpc",
        subscriptions: subscriptions(),
        fetch: async (_url, init) => {
          attemptIndex++;
          seenAuthHeaders.push(init?.headers?.get("authorization") ?? null);
          if (attemptIndex === 1) {
            return new Response(
              JSON.stringify({ type: "failure", code: "BadContext", message: "expired" }),
              { status: 401, headers: { "content-type": "application/json" } },
            );
          }
          if (attemptIndex === 2) {
            const stream = new ReadableStream({
              start(controller) {
                controller.enqueue(
                  encoder.encode(
                    `${feedSseFrame({ type: "ready", scope: "t1", rev: "e1:1" }, "e1:1")}data: {"type":"failure","code":"Unavailable","message":"service unavailable"}\n\n`,
                  ),
                );
                controller.close();
              },
            });
            return new Response(stream, {
              status: 200,
              headers: { "content-type": "text/event-stream" },
            });
          }
          return new Response(JSON.stringify({ type: "middleware_error", error: "forbidden" }), {
            status: 403,
            headers: { "content-type": "application/json" },
          });
        },
      }),
    });
    const scopedAuth = withContext(authClient, {
      auth: { id: "alice", value: async () => `Bearer tok-${++authCalls}` },
    });
    const authUtils = createTanstackQueryUtils(scopedAuth, { freshness: freshness() });
    const authQc = new QueryClient();
    const authEvents: ChangeFeedEvent[] = [];
    const authFeed = attachChangeFeed(authQc, authUtils.changes, {
      onEvent: (ev) => authEvents.push(ev),
    });
    try {
      await tick(900);
      expect(seenAuthHeaders).toEqual(["Bearer tok-1", "Bearer tok-2", "Bearer tok-3"]);
      expect(authEvents).toEqual([{ type: "ready", scope: "t1", rev: "e1:1" }]);
      expect(authFeed.getSnapshot().status).toBe("error");
      expect(authFeed.getSnapshot().error?.status).toBe(403);
    } finally {
      authFeed.unsubscribe();
      authQc.clear();
    }
  });
});
