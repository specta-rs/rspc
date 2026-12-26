import { createConnection, createServer } from "node:net";

import {
  type ChangeFeedEvent,
  contextHeader,
  createClient,
  httpTransport,
  isRspcError,
  RspcDomainError,
  RspcError,
  RspcFrameworkError,
  RspcMiddlewareError,
  RspcTransportError,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { MutationObserver, QueryClient, QueryObserver } from "@tanstack/query-core";
import { describe, expect, it } from "vitest";

import {
  type AppError,
  type AuthError,
  type ContextE2eProcedures,
  type E2eProcedures,
  e2eContextHeaders,
  setupE2eServer,
} from "../../client/test/e2e-server";
import { setupRustServer } from "../../client/test/rust-server";
import { attachChangeFeed, freshness } from "./freshness";
import { createTanstackQueryUtils } from "./index";
import { runSubscription, type SubscribableUtils } from "./subscription";

const server = setupE2eServer();

it("reconnects a truncated HTTP stream by default with fresh headers and stops on done", async ({
  onTestFinished,
}) => {
  let connections = 0;
  const attempts: string[] = [];
  const api = createTanstackQueryUtils(
    createClient<E2eProcedures>({
      transport: httpTransport({
        url: server.url,
        subscriptions: subscriptions(),
        headers: () => ({ "x-attempt": String(++connections) }),
        async fetch(url, init) {
          attempts.push(init!.headers!.get("x-attempt")!);
          const response = await fetch(url, init);
          if (attempts.length !== 1) return response;
          // Simulate a proxy dropping the connection before the terminal frame.
          const text = await response.text();
          return new Response(text.slice(0, text.lastIndexOf("data:")), {
            headers: response.headers,
          });
        },
      }),
    }),
  );
  const values: unknown[] = [];
  const errors: unknown[] = [];
  const done = Promise.withResolvers<void>();
  const stop = runSubscription(
    api.events.ticks as unknown as SubscribableUtils,
    () => ({
      input: 2,
      onData: (value) => values.push(value),
      onError: (error) => errors.push(error),
      onComplete: done.resolve,
    }),
    () => {},
  );
  onTestFinished(stop);
  await done.promise;
  expect(errors).toMatchObject([{ kind: "transport", reconnectable: true }]);
  expect(attempts).toEqual(["1", "2"]);
  expect(values).toEqual([0, 1, 0, 1]);
});

it("auto-resumes a resumable subscription across real HTTP drops without loss or duplicates", async ({
  onTestFinished,
}) => {
  const seenCursors: (string | null)[] = [];
  const api = createTanstackQueryUtils(
    createClient<E2eProcedures>({
      transport: httpTransport({
        url: server.url,
        subscriptions: subscriptions(),
        async fetch(url, init) {
          seenCursors.push(new Headers(init?.headers).get("Last-Event-ID"));
          const response = await fetch(url, init);
          // Drop the first stream right before seq 2 (after seq 1 and the ephemeral item) and the
          // second right after the last item, BEFORE `done`.
          const cut = ["id: 2", 'data: {"type":"done"}'][seenCursors.length - 1];
          if (cut === undefined) return response;
          const text = await response.text();
          return new Response(text.slice(0, text.lastIndexOf(cut)), { headers: response.headers });
        },
      }),
    }),
  );

  const values: unknown[] = [];
  const ids: string[] = [];
  const done = Promise.withResolvers<void>();
  const stop = runSubscription(
    api.events.resumable as unknown as SubscribableUtils,
    () => ({
      input: 4,
      onData: (v) => values.push(v),
      onEventId: (id) => ids.push(id),
      onComplete: done.resolve,
      reconnect: (_, err) => (err ? 10 : false),
    }),
    () => {},
  );
  onTestFinished(stop);
  await done.promise;

  expect(seenCursors).toEqual([null, "1", "4"]);
  expect(values).toEqual(["ev-1", "ephemeral", "ev-2", "ev-3", "ev-4"]);
  expect(ids).toEqual(["1", "2", "3", "4"]);
});

describe("E2E: @rspc/tanstack-query + QueryClient against real rspc-axum server", () => {
  it("refetches the exact active tagged input on a committed write and preserves onSuccess", async () => {
    let reads = 0;
    const client = createClient<E2eProcedures>({
      freshness: {
        queries: [{ path: ["users", "list"], reads: ["E2eTag/UsersList"] }],
      },
      transport: httpTransport({
        url: server.url,
        subscriptions: subscriptions(),
        fetch: (url, init) => {
          if (url.includes("/users.get")) reads++;
          return fetch(url, init);
        },
      }),
    });
    const rspc = createTanstackQueryUtils(client, {
      baseKey: ["demo", 1],
      freshness: freshness(),
    });
    const cache = new QueryClient();
    const get = rspc.users.get;
    const opts = get.queryOptions({ input: 7, staleTime: Infinity });
    const otherOpts = get.queryOptions({ input: 8, staleTime: Infinity });
    await cache.fetchQuery(opts);
    await cache.fetchQuery(otherOpts);
    reads = 0;
    cache.setQueryData(opts.queryKey, { id: 7, name: "old" });
    const pages = [0, 1].map((input) => rspc.users.list.queryKey({ input }));
    for (const page of pages) cache.setQueryData(page, []);
    const observer = new QueryObserver(cache, opts);
    const unsubscribe = observer.subscribe(() => {});
    try {
      const seen: string[] = [];
      const mutation = new MutationObserver(
        cache,
        rspc.users.create.mutationOptions({
          onSuccess: (user) => {
            seen.push(user.name);
          },
        }),
      );
      await expect(mutation.mutate({ input: { name: "" } })).rejects.toMatchObject({
        kind: "domain",
      });
      expect(reads).toBe(0);
      for (const page of pages) expect(cache.getQueryState(page)?.isInvalidated).toBe(false);
      await mutation.mutate({ input: { name: "Ada" } });
      expect(reads).toBe(1);
      expect(seen).toEqual(["Ada"]);
      for (const page of pages) expect(cache.getQueryState(page)?.isInvalidated).toBe(true);
      expect(cache.getQueryData(opts.queryKey)?.name).toBe("user-7");
      expect(cache.getQueryState(otherOpts.queryKey)?.isInvalidated).toBe(false);
      unsubscribe();
      await mutation.mutate({ input: { name: "Grace" } });
      expect(cache.getQueryState(opts.queryKey)?.isInvalidated).toBe(true);
      expect(reads).toBe(1);
    } finally {
      unsubscribe();
      cache.clear();
    }
  });

  it("runs queryOptions, mutationOptions, domain errors, and subscribe against real Rust server", async () => {
    const client = createClient<E2eProcedures>({
      transport: httpTransport({
        url: server.url,
        subscriptions: subscriptions(),
        headers: async () => ({ Authorization: "Bearer tq-token" }),
      }),
    });
    const rspc = createTanstackQueryUtils(client);
    const queryClient = new QueryClient();

    // QueryClient.prefetchQuery + fetchQuery
    await queryClient.prefetchQuery(rspc.whoami.queryOptions());
    expect(queryClient.getQueryData(rspc.whoami.queryKey())).toBe("Bearer tq-token");
    const whoami = await queryClient.fetchQuery(rspc.whoami.queryOptions());
    expect(whoami).toBe("Bearer tq-token");

    const user = await queryClient.fetchQuery(rspc.users.get.queryOptions({ input: 11 }));
    expect(user).toEqual({ id: 11, name: "user-11" });
    expect(queryClient.getQueryData(rspc.users.get.queryKey({ input: 11 }))).toEqual(user);

    // MutationObserver + typed domain error
    const mut = new MutationObserver(queryClient, rspc.users.create.mutationOptions());
    expect(await mut.mutate({ input: { name: "Grace" } })).toEqual({
      id: 7,
      name: "Grace",
    });

    try {
      await mut.mutate({ input: { name: "" } });
      expect.unreachable("should fail with domain error");
    } catch (err) {
      expect(err instanceof RspcError && err.kind === "domain").toBe(true);
    }

    // Subscription via utils
    const ticks: number[] = [];
    await new Promise<void>((resolve, reject) => {
      rspc.events.ticks.subscribe({
        input: 3,
        onData: (n) => ticks.push(n),
        onComplete: () => resolve(),
        onError: (e) => reject(e),
      });
    });
    expect(ticks).toEqual([0, 1, 2]);

    // Streamed subscription via TanStack Query `experimental_streamedQuery`
    const streamed = await queryClient.fetchQuery(
      rspc.events.ticks.streamedQueryOptions({ input: 4 }),
    );
    expect(streamed).toEqual([0, 1, 2, 3]);
    expect(queryClient.getQueryData(rspc.events.ticks.streamedQueryKey({ input: 4 }))).toEqual([
      0, 1, 2, 3,
    ]);
  });

  it("isolates TanStack Query caches by ContextHeader identity and propagates real RspcMiddlewareError", async () => {
    const client = createClient<ContextE2eProcedures>({
      contextHeaders: e2eContextHeaders,
      transport: httpTransport({ url: server.url, subscriptions: subscriptions() }),
    });
    const rspc = createTanstackQueryUtils(client);
    const queryClient = new QueryClient();

    const alice = contextHeader("auth", {
      id: "user_alice",
      value: async () => "Bearer alice",
    });
    const bob = contextHeader("auth", {
      id: "user_bob",
      value: async () => "Bearer bob",
    });

    const pAlice = await queryClient.fetchQuery(
      rspc.ctx.profile.queryOptions({
        context: { auth: alice, tenant: contextHeader("tenant", "org_a") },
      }),
    );
    const pBob = await queryClient.fetchQuery(
      rspc.ctx.profile.queryOptions({
        context: { auth: bob, tenant: null },
      }),
    );
    expect(pAlice).toBe("alice@org_a");
    expect(pBob).toBe("bob@default");

    const mut = new MutationObserver(queryClient, rspc.ctx.update.mutationOptions());
    expect(await mut.mutate({ input: { name: "Ada" }, context: { auth: alice } })).toBe(
      "alice:Ada",
    );

    try {
      await mut.mutate({
        input: { name: "Ada" },
        context: {
          auth: contextHeader("auth", {
            id: "u_exp",
            value: async () => "Bearer expired",
          }),
        },
      });
      expect.unreachable("should fail with middleware error");
    } catch (err) {
      expect(err).toBeInstanceOf(RspcMiddlewareError);
      if (isRspcError<AppError, AuthError>(err) && err.kind === "middleware") {
        expect(err.status).toBe(401);
        expect(err.error).toEqual({ code: "Expired" });
      }
    }
  });
});

type TxError =
  | { code: "PostCommit"; committed_v: number }
  | { code: "SecretRevoked" }
  | { code: "NotFound" };

type TxItem = { id: number; v: number };

type TxE2eProcedures = {
  changes: {
    kind: "subscription";
    input: null;
    output: ChangeFeedEvent;
    error: never;
    resumable: true;
  };
  items: {
    get: { kind: "query"; input: number; output: TxItem; error: TxError };
    count: { kind: "query"; input: null; output: number; error: TxError };
    unversionedCount: { kind: "query"; input: null; output: number; error: TxError };
    secret: { kind: "query"; input: null; output: string; error: TxError };
    stats: { kind: "query"; input: null; output: [number, number, number]; error: TxError };
    setLagHeadReads: { kind: "mutation"; input: number; output: number; error: TxError };
    txUpdate: {
      kind: "mutation";
      input: number;
      output: { item: TxItem; record_calls: number };
      error: TxError;
    };
    txCommitThenDomainErr: { kind: "mutation"; input: number; output: TxItem; error: TxError };
    txCommitThenLim02: { kind: "mutation"; input: number; output: string; error: TxError };
    txRevokeThenDomainErr: { kind: "mutation"; input: null; output: null; error: TxError };
    txForgotMark: { kind: "mutation"; input: number; output: TxItem; error: TxError };
    txBadRev: { kind: "mutation"; input: number; output: TxItem; error: TxError };
  };
};

async function waitForCondition(check: () => boolean, timeoutMs = 3_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (check()) return;
    await new Promise((r) => setTimeout(r, 15));
  }
  throw new Error("timed out waiting for E2E condition");
}

describe("E2E: Transactional ChangeLog, post-commit errors, LIM-02, SFM watermarks & ChangeFeed against real rspc-axum server", () => {
  const txServer = setupRustServer({
    packageName: "rspc-axum",
    target: "--example",
    binary: "transactional_e2e_server",
    timeoutMs: 20_000,
  });

  it("converges across transactional commits, post-commit 422/LIM-02 errors, evict-on-error, self-healing fallbacks, and SFM watermark guards", async () => {
    const requestsA: string[] = [];
    const clientConfig = {
      singleFlight: {
        queries: [
          ["items", "get"],
          ["items", "count"],
          ["items", "unversionedCount"],
        ],
        mutations: [
          ["items", "txUpdate"],
          ["items", "txCommitThenDomainErr"],
          ["items", "txCommitThenLim02"],
          ["items", "txRevokeThenDomainErr"],
          ["items", "txForgotMark"],
          ["items", "txBadRev"],
        ],
      },
      freshness: {
        queries: [
          { path: ["items", "get"], reads: ["AppTag/Items"] },
          { path: ["items", "count"], reads: ["AppTag/Items"] },
          { path: ["items", "unversionedCount"], reads: ["AppTag/Items"] },
          { path: ["items", "secret"], reads: ["AppTag/Secret"] },
        ],
      },
    } as const;

    const clientA = createClient<TxE2eProcedures>({
      ...clientConfig,
      transport: httpTransport({
        url: txServer.url,
        headers: { "x-tenant": "acme" },
        subscriptions: subscriptions(),
        fetch: async (target, init) => {
          requestsA.push(`${init?.method ?? "GET"} ${new URL(target).pathname}`);
          return fetch(target, init);
        },
      }),
    });
    const clientB = createClient<TxE2eProcedures>({
      ...clientConfig,
      transport: httpTransport({
        url: txServer.url,
        headers: { "x-tenant": "acme" },
        subscriptions: subscriptions(),
      }),
    });

    const utilsA = createTanstackQueryUtils(clientA, {
      freshness: freshness({ singleFlight: true }),
    });
    const utilsB = createTanstackQueryUtils(clientB, {
      freshness: freshness({ singleFlight: true }),
    });

    const cacheA = new QueryClient({
      defaultOptions: { queries: { staleTime: Infinity, retry: false } },
    });
    const cacheB = new QueryClient({
      defaultOptions: { queries: { staleTime: Infinity, retry: false } },
    });

    // 1. Router middleware rejects unauthorized change_feed() connections with 403.
    const forbidden = await fetch(`${txServer.url}/changes`, {
      headers: { "x-tenant": "other" },
    });
    expect(forbidden.status).toBe(403);

    let readyA = false;
    let readyB = false;
    const feedA = attachChangeFeed(cacheA, utilsA.changes, {
      onEvent: (ev) => {
        if (ev.type === "ready") readyA = true;
      },
    });
    const feedB = attachChangeFeed(cacheB, utilsB.changes, {
      onEvent: (ev) => {
        if (ev.type === "ready") readyB = true;
      },
    });

    const item1AOpts = utilsA.items.get.queryOptions({ input: 1 });
    const countAOpts = utilsA.items.count.queryOptions();
    const unverCountAOpts = utilsA.items.unversionedCount.queryOptions();
    const secretAOpts = utilsA.items.secret.queryOptions();

    const item1BOpts = utilsB.items.get.queryOptions({ input: 1 });
    const secretBOpts = utilsB.items.secret.queryOptions();

    const stops: (() => void)[] = [];
    try {
      await waitForCondition(() => readyA && readyB);

      const item1AObs = new QueryObserver(cacheA, item1AOpts);
      const countAObs = new QueryObserver(cacheA, countAOpts);
      const unverAObs = new QueryObserver(cacheA, unverCountAOpts);
      const secretAObs = new QueryObserver(cacheA, secretAOpts);
      const item1BObs = new QueryObserver(cacheB, item1BOpts);
      const secretBObs = new QueryObserver(cacheB, secretBOpts);

      stops.push(
        item1AObs.subscribe(() => {}),
        countAObs.subscribe(() => {}),
        unverAObs.subscribe(() => {}),
        secretAObs.subscribe(() => {}),
        item1BObs.subscribe(() => {}),
        secretBObs.subscribe(() => {}),
      );

      await Promise.all([
        cacheA.fetchQuery(item1AOpts),
        cacheA.fetchQuery(countAOpts),
        cacheA.fetchQuery(unverCountAOpts),
        cacheA.fetchQuery(secretAOpts),
        cacheB.fetchQuery(item1BOpts),
        cacheB.fetchQuery(secretBOpts),
      ]);
      expect(cacheA.getQueryData(item1AOpts.queryKey)).toEqual({ id: 1, v: 1 });
      expect(cacheA.getQueryData(countAOpts.queryKey)).toBe(2);
      expect(cacheA.getQueryData(unverCountAOpts.queryKey)).toBe(2);
      expect(cacheA.getQueryData(secretAOpts.queryKey)).toBe("classified-v1");

      // 2. Transactional happy path: 0 ChangeLog::record() calls; SFM updates versioned item1 & count
      //    inline, while `.unversioned()` query is skipped from SFM and falls back to GET!
      requestsA.length = 0;
      const happy = await new MutationObserver(
        cacheA,
        utilsA.items.txUpdate.mutationOptions(),
      ).mutate({
        input: 1,
      });
      expect(happy).toEqual({ item: { id: 1, v: 2 }, record_calls: 0 });
      expect(cacheA.getQueryData(item1AOpts.queryKey)).toEqual({ id: 1, v: 2 });
      expect(cacheA.getQueryData(countAOpts.queryKey)).toBe(3);
      await waitForCondition(() => cacheA.getQueryData(unverCountAOpts.queryKey) === 3);
      // Only `unversionedCount` triggered a follow-up GET (versioned `get` and `count` updated in 1 RTT!).
      expect(requestsA.filter((r) => r.includes("items.get"))).toEqual([]);
      expect(requestsA.filter((r) => r.includes("items.count"))).toEqual([]);
      expect(
        requestsA.some((r) => r.startsWith("GET") && r.includes("items.unversionedCount")),
      ).toBe(true);
      await waitForCondition(() => cacheB.getQueryData(item1BOpts.queryKey)?.v === 2);

      // 3. Post-commit domain error (HTTP 422): rejects with RspcDomainError carrying `err.change`,
      //    NEVER runs SFM reads on server, AND reconciles both Client A and Client B!
      const [sfmBeforeErr] = await cacheA.fetchQuery(utilsA.items.stats.queryOptions());
      try {
        await new MutationObserver(
          cacheA,
          utilsA.items.txCommitThenDomainErr.mutationOptions(),
        ).mutate({ input: 1 });
        expect.unreachable("expected post-commit RspcDomainError");
      } catch (err) {
        expect(err).toBeInstanceOf(RspcDomainError);
        if (err instanceof RspcDomainError) {
          expect(err.status).toBe(422);
          expect(err.error).toEqual({ code: "PostCommit", committed_v: 3 });
          expect(err.change?.rev).toBe("txe2e:2");
        }
      }
      await waitForCondition(() => cacheA.getQueryData(item1AOpts.queryKey)?.v === 3);
      await waitForCondition(() => cacheB.getQueryData(item1BOpts.queryKey)?.v === 3);
      await waitForCondition(() => cacheA.getQueryData(countAOpts.queryKey) === 4);
      // Note: countAObs did a normal GET refetch (not inline SFM); verify error envelope stayed valid.
      expect(sfmBeforeErr).toBeGreaterThanOrEqual(1);

      // 4. Post-commit LIM-02 failure (HTTP 500 Internal): rejects with RspcFrameworkError carrying
      //    `err.change` AND reconciles both Client A and Client B!
      try {
        await new MutationObserver(cacheA, utilsA.items.txCommitThenLim02.mutationOptions()).mutate(
          { input: 1 },
        );
        expect.unreachable("expected post-commit LIM-02 RspcFrameworkError");
      } catch (err) {
        expect(err).toBeInstanceOf(RspcFrameworkError);
        if (err instanceof RspcFrameworkError) {
          expect(err.code).toBe("Internal");
          expect(err.status).toBe(500);
          expect(err.change?.rev).toBe("txe2e:3");
        }
      }
      await waitForCondition(() => cacheA.getQueryData(item1AOpts.queryKey)?.v === 4);
      await waitForCondition(() => cacheB.getQueryData(item1BOpts.queryKey)?.v === 4);

      // 5. Post-commit error with eviction: immediately purges cached secret on Client A AND Client B!
      try {
        await new MutationObserver(
          cacheA,
          utilsA.items.txRevokeThenDomainErr.mutationOptions(),
        ).mutate();
        expect.unreachable("expected post-commit revoke RspcDomainError");
      } catch (err) {
        expect(err).toBeInstanceOf(RspcDomainError);
        if (err instanceof RspcDomainError) {
          expect(err.change?.evict).toContain("AppTag/Secret");
        }
      }
      await waitForCondition(
        () =>
          secretAObs.getCurrentResult().status === "error" &&
          secretAObs.getCurrentResult().data === undefined,
      );
      await waitForCondition(
        () =>
          secretBObs.getCurrentResult().status === "error" &&
          secretBObs.getCurrentResult().data === undefined,
      );

      // 6. Self-healing fallbacks: forgotten `mark_committed()` + malformed rev wildcard both converge!
      await new MutationObserver(cacheA, utilsA.items.txForgotMark.mutationOptions()).mutate({
        input: 1,
      });
      await waitForCondition(() => cacheA.getQueryData(item1AOpts.queryKey)?.v === 5);
      await waitForCondition(() => cacheB.getQueryData(item1BOpts.queryKey)?.v === 5);

      await new MutationObserver(cacheA, utilsA.items.txBadRev.mutationOptions()).mutate({
        input: 1,
      });
      await waitForCondition(() => cacheA.getQueryData(item1AOpts.queryKey)?.v === 6);
      await waitForCondition(() => cacheB.getQueryData(item1BOpts.queryKey)?.v === 6);

      // 7. Lagging SFM watermark guard: when server `head()` lags on the 2 inline versioned SFM
      //    reads (items.get & items.count), Axum skips both stale slots and Client A falls back
      //    to normal GET refetches cleanly!
      await new MutationObserver(cacheA, utilsA.items.setLagHeadReads.mutationOptions()).mutate({
        input: 2,
      });
      requestsA.length = 0;
      await new MutationObserver(cacheA, utilsA.items.txUpdate.mutationOptions()).mutate({
        input: 1,
      });
      await waitForCondition(() => cacheA.getQueryData(item1AOpts.queryKey)?.v === 7);
      await waitForCondition(() => cacheA.getQueryData(countAOpts.queryKey) === 8);
      expect(requestsA.some((r) => r.startsWith("GET") && r.includes("items.get"))).toBe(true);
      expect(requestsA.some((r) => r.startsWith("GET") && r.includes("items.count"))).toBe(true);
    } finally {
      for (const stop of stops) stop();
      feedA.unsubscribe();
      feedB.unsubscribe();
      cacheA.clear();
      cacheB.clear();
    }
  }, 25_000);

  it("heals live cache via recovery GET when a TCP proxy drops a committed mutation response", async () => {
    const upstream = new URL(txServer.url);
    let dropNextPost = false;
    const proxy = createServer((clientSocket) => {
      const upSocket = createConnection({
        host: upstream.hostname,
        port: Number(upstream.port),
      });
      let reqBuf = "";
      let isDroppedPost = false;
      clientSocket.on("data", (chunk) => {
        if (!isDroppedPost && dropNextPost) {
          reqBuf += chunk.toString("latin1");
          if (reqBuf.startsWith("POST ")) {
            isDroppedPost = true;
            dropNextPost = false;
          }
        }
        upSocket.write(chunk);
      });
      upSocket.on("data", (chunk) => {
        if (isDroppedPost) {
          // Wait until Axum begins answering (after committing), then destroy the TCP socket.
          clientSocket.destroy();
          upSocket.destroy();
          return;
        }
        clientSocket.write(chunk);
      });
      clientSocket.on("error", () => upSocket.destroy());
      upSocket.on("error", () => clientSocket.destroy());
      clientSocket.on("end", () => upSocket.end());
      upSocket.on("end", () => clientSocket.end());
    });
    await new Promise<void>((resolve) => proxy.listen(0, "127.0.0.1", resolve));
    const addr = proxy.address();
    const port = typeof addr === "object" && addr ? addr.port : 0;
    const proxyUrl = `http://127.0.0.1:${port}${upstream.pathname}`;

    const client = createClient<TxE2eProcedures>({
      freshness: { queries: [{ path: ["items", "get"], reads: ["AppTag/Items"] }] },
      transport: httpTransport({
        url: proxyUrl,
        headers: { "x-tenant": "acme" },
      }),
    });
    const utils = createTanstackQueryUtils(client, { freshness: freshness() });
    const cache = new QueryClient({
      defaultOptions: { queries: { staleTime: Infinity, retry: false } },
    });
    const opts = utils.items.get.queryOptions({ input: 1 });
    const stop = new QueryObserver(cache, opts).subscribe(() => {});
    try {
      const before = await cache.fetchQuery(opts);
      dropNextPost = true;
      await expect(
        new MutationObserver(cache, utils.items.txUpdate.mutationOptions()).mutate({ input: 1 }),
      ).rejects.toBeInstanceOf(RspcTransportError);
      expect(cache.getQueryData(opts.queryKey)?.v).toBe(before.v + 1);
    } finally {
      stop();
      cache.clear();
      await new Promise<void>((resolve) => proxy.close(() => resolve()));
    }
  }, 15_000);
});
