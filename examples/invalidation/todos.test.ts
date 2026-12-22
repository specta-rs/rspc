import { createClient, httpTransport } from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { attachChangeFeed, freshness } from "@rspc/tanstack-query/freshness";
import {
  InfiniteQueryObserver,
  MutationObserver,
  QueryClient,
  QueryObserver,
} from "@tanstack/query-core";
import { expect, it } from "vitest";

import { setupRustServer } from "../../packages/client/test/rust-server";
import { type Procedures, rpc } from "./bindings";

let url: string;
setupRustServer({
  packageName: "example-invalidation",
  target: "--bin",
  binary: "example-invalidation",
  timeoutMs: 15_000,
  onReady: (address) => {
    url = address;
  },
});

async function waitFor(check: () => boolean, timeoutMs = 2_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (check()) return;
    await new Promise((r) => setTimeout(r, 15));
  }
  throw new Error("timed out waiting for condition");
}

it("runs end-to-end freshness: enum tags, 1-RTT infinite SFM, ETag zero-rerender, in-router change_feed(), and evict", async () => {
  const requestsA: string[] = [];
  const clientA = createClient<Procedures>({
    ...rpc,
    transport: httpTransport({
      url,
      headers: { "x-tenant": "acme" },
      subscriptions: subscriptions(),
      fetch: async (target, init) => {
        requestsA.push(`${init?.method} ${target}`);
        return fetch(target, init);
      },
    }),
  });
  const clientB = createClient<Procedures>({
    ...rpc,
    transport: httpTransport({
      url,
      headers: { "x-tenant": "acme" },
      subscriptions: subscriptions(),
    }),
  });

  const utilsA = createTanstackQueryUtils(clientA, {
    freshness: freshness({
      singleFlight: {
        maxCandidates: 8,
        maxReads: 8,
        maxInfinitePages: 5,
        timeoutMs: 400,
      },
    }),
  });
  const utilsB = createTanstackQueryUtils(clientB, {
    freshness: freshness({ singleFlight: true }),
  });

  const cacheA = new QueryClient({
    defaultOptions: { queries: { staleTime: Infinity } },
  });
  const cacheB = new QueryClient({
    defaultOptions: { queries: { staleTime: Infinity, retry: false } },
  });

  // 1. Verify router middleware rejects unauthorized tenant on `changes` with 403.
  const forbiddenRes = await fetch(`${url}/changes`, {
    headers: { "x-tenant": "other" },
  });
  expect(forbiddenRes.status).toBe(403);

  // 2. Attach live in-router `changes` feeds to both Client A and Client B.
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

  try {
    await waitFor(() => readyA && readyB);

    // Populate Client A: detail #3, 2-page open infinite list ([1,2], [3,4]), total count (4), and notice.
    const todo3Opts = utilsA.todos.get.queryOptions({ input: 3 });
    const todo2Opts = utilsA.todos.get.queryOptions({ input: 2 });
    const countOpts = utilsA.todos.count.queryOptions();
    const noticeOpts = utilsA.todos.notice.queryOptions();
    const openListOpts = utilsA.todos.list.infiniteQueryOptions({
      input: { done: false, limit: 2 },
    });

    await cacheA.fetchQuery(todo3Opts);
    await cacheA.fetchQuery(todo2Opts);
    const initialCount = await cacheA.fetchQuery(countOpts);
    expect(initialCount).toBe(4);
    expect(await cacheA.fetchQuery(noticeOpts)).toBe("maintenance-at-midnight");

    const infObsA = new InfiniteQueryObserver(cacheA, openListOpts);
    const stopInfA = infObsA.subscribe(() => {});
    await infObsA.refetch();
    await infObsA.fetchNextPage();
    const beforePages = cacheA.getQueryData(openListOpts.queryKey)!;
    expect(beforePages.pages.map((p) => p.items.map((t) => t.id))).toEqual([
      [1, 2],
      [3, 4],
    ]);
    const page0Ref = beforePages.pages[0];

    // Populate Client B with todo #3 and notice so we verify live SSE convergence!
    const todo3OptsB = utilsB.todos.get.queryOptions({ input: 3 });
    const noticeOptsB = utilsB.todos.notice.queryOptions();
    const stopTodo3B = new QueryObserver(cacheB, todo3OptsB).subscribe(() => {});
    const noticeObsB = new QueryObserver(cacheB, noticeOptsB);
    const stopNoticeB = noticeObsB.subscribe(() => {});
    await cacheB.fetchQuery(todo3OptsB);
    await cacheB.fetchQuery(noticeOptsB);
    expect(noticeObsB.getCurrentResult().data).toBe("maintenance-at-midnight");

    // Keep Client A's detail #3, count, and open infinite list active.
    const stopTodo3A = new QueryObserver(cacheA, todo3Opts).subscribe(() => {});
    let countRenders = 0;
    const stopCountA = new QueryObserver(cacheA, countOpts).subscribe(() => {
      countRenders++;
    });
    countRenders = 0;

    try {
      // 3. Complete todo #3 from Client A -> SINGLE POST RTT updates:
      //    - todo #3 detail (changed)
      //    - 2-page open infinite list (page 0 unchanged ref preserved, page 1 updated to [4]!)
      //    - total count (unchanged: true -> zero extra network bytes, zero re-render!)
      //    - todo #2 stays completely fresh (not invalidated!)
      //    - early SSE echo on Client A is deduplicated (0 extra GETs!)
      requestsA.length = 0;
      await new MutationObserver(cacheA, utilsA.todos.complete.mutationOptions()).mutate({
        input: 3,
      });

      expect(requestsA).toEqual([`POST ${url}/todos.complete`]);
      expect(cacheA.getQueryData(todo3Opts.queryKey)).toEqual({
        id: 3,
        done: true,
      });
      expect(cacheA.getQueryState(todo2Opts.queryKey)?.isInvalidated).toBe(false);
      const afterPages = cacheA.getQueryData(openListOpts.queryKey)!;
      expect(afterPages.pages.map((p) => p.items.map((t) => t.id))).toEqual([[1, 2], [4]]);
      // Page 0 was unchanged on the server -> exact same JS object reference preserved!
      expect(afterPages.pages[0]).toBe(page0Ref);
      // Total count stayed 4 -> server returned `unchanged: true` -> 0 re-renders!
      expect(countRenders).toBe(0);

      // 4. Client B converges automatically via live in-router `changes` subscription!
      await waitFor(() => cacheB.getQueryData(todo3OptsB.queryKey)?.done === true);
      // Client A must NOT have fired any duplicate GET from its own SSE echo!
      await new Promise((r) => setTimeout(r, 50));
      expect(requestsA).toEqual([`POST ${url}/todos.complete`]);

      // 5. Create todo #5 from Client B -> Client A's count & open list update via SSE!
      await new MutationObserver(cacheB, utilsB.todos.create.mutationOptions()).mutate();
      await waitFor(() => cacheA.getQueryData(countOpts.queryKey) === 5);

      // 6. Delete notice from Client A -> `evict` removes unobserved query on A, and resets
      //    + transitions mounted QueryObserver on B cleanly to domain error (no stale notice!).
      await new MutationObserver(cacheA, utilsA.todos.deleteNotice.mutationOptions()).mutate();
      expect(cacheA.getQueryCache().find({ queryKey: noticeOpts.queryKey })).toBeUndefined();
      await waitFor(() => noticeObsB.getCurrentResult().status === "error");
      expect(noticeObsB.getCurrentResult().data).toBeUndefined();
    } finally {
      stopTodo3A();
      stopCountA();
      stopTodo3B();
      stopNoticeB();
      stopInfA();
    }
  } finally {
    feedA.unsubscribe();
    feedB.unsubscribe();
    cacheA.clear();
    cacheB.clear();
  }
});
