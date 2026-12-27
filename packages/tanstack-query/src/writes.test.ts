import {
  createClient,
  createUpload,
  type FileRoute,
  httpTransport,
  type RouteContext,
  u64,
  withContext,
} from "@rspc/client";
import {
  dehydrate,
  hydrate,
  InfiniteQueryObserver,
  MutationObserver,
  onlineManager,
  QueryClient,
  QueryObserver,
} from "@tanstack/query-core";
import { afterEach, describe, expect, expectTypeOf, it, vi } from "vitest";

import { freshness, reconcileChange } from "./freshness";
import { createTanstackQueryUtils, uploadMutationOptions } from "./index";
import { applyChangeFeedEvent } from "./invalidation";

type Photo = {
  kind: "upload";
  input: { album: number };
  output: string;
  error: "TooManyPhotos";
  context: { uploadKey: "secret" };
};
const photos = {
  kind: "upload",
  path: "/files/photos",
  maxBytes: 1024,
  context: { uploadKey: { header: "x-upload-key", required: true, secret: true } },
} as FileRoute<Photo>;
type Procedures = {
  album: { kind: "query"; input: number; output: number; error: never };
  other: { kind: "query"; input: null; output: number; error: never };
  touch: { kind: "mutation"; input: string; output: null; error: never };
} & RouteContext<{ uploadKey: "secret" }>;

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
const variables = { meta: { album: 1 }, file: new Blob(["x"]) };

/** One server for the RPC endpoint and the file route, through the global `fetch` both use. */
function setup(engine: boolean, upload: () => Response | Promise<Response>) {
  const reads: string[] = [];
  const uploads: Headers[] = [];
  vi.stubGlobal("fetch", async (url: string, init: RequestInit) => {
    if (url === "http://test/files/photos") {
      uploads.push(new Headers(init.headers));
      return upload();
    }
    const name = new URL(url).pathname.split("/").at(-1)!;
    reads.push(name);
    const tag = name === "album" ? "Album/1" : "Other";
    return json({
      type: "ok",
      data: reads.length,
      fresh: { tags: [tag], etag: String(reads.length) },
    });
  });
  const client = createClient<Procedures>({
    context: { keys: { uploadKey: { http: "x-upload-key", secret: true } }, procedures: [] },
    transport: httpTransport({ url: "http://test/rpc" }),
  });
  const root = createTanstackQueryUtils(client, engine ? { freshness: freshness() } : {});
  const as = (id: string) => withContext(root, { uploadKey: { id, value: () => `key-${id}` } });
  const qc = new QueryClient({
    defaultOptions: { queries: { staleTime: Infinity, retry: false } },
  });
  const watch = async () => {
    const api = as("ada");
    const stops = [api.album.queryOptions({ input: 1 }), api.other.queryOptions()].map((options) =>
      new QueryObserver(qc, options as never).subscribe(() => {}),
    );
    await vi.waitFor(() => expect(qc.isFetching()).toBe(0));
    reads.length = 0;
    return () => stops.forEach((stop) => stop());
  };
  const options = (id = "ada") => uploadMutationOptions(as(id), photos, { baseUrl: "http://test" });
  return { qc, reads, uploads, options, watch, as };
}

afterEach(() => {
  onlineManager.setOnline(true);
  vi.unstubAllGlobals();
});

describe("uploads as mutations", () => {
  const change = { tags: ["Album/1"], evict: [] };

  it("refetches exactly what the receipt names before it settles", async () => {
    const { qc, reads, options, watch } = setup(true, () =>
      json({ type: "ok", data: "id", change }),
    );
    const stop = await watch();
    const upload = new MutationObserver(qc, options());
    const id = await upload.mutate(variables);
    expectTypeOf(id).toEqualTypeOf<string>();
    expect([id, reads, qc.isFetching()]).toEqual(["id", ["album"], 0]);
    stop();
  });

  it("reconciles an upload that failed after its commit or got no answer, and leaves refused ones alone", async () => {
    for (const [engine, reply, write, refetched] of [
      [
        true,
        () => json({ type: "error", error: "TooManyPhotos", change }, 422),
        "unknown",
        ["album"],
      ],
      [true, () => Promise.reject(new TypeError("lost")), "unknown", ["album", "other"]],
      [false, () => Promise.reject(new TypeError("lost")), "unknown", ["album", "other"]],
      [
        true,
        () => json({ type: "failure", code: "PayloadTooLarge", message: "" }, 413),
        "rejected",
        [],
      ],
    ] as const) {
      const { qc, reads, options, watch } = setup(engine, reply);
      const stop = await watch();
      await expect(new MutationObserver(qc, options()).mutate(variables)).rejects.toMatchObject({
        write,
      });
      expect(reads.toSorted()).toEqual(refetched);
      stop();
    }
  });

  it("takes refreshed reads from the reply once both sides opted in", async () => {
    const offers: unknown[] = [];
    const reads: string[] = [];
    vi.stubGlobal("fetch", async (url: string, init: RequestInit) => {
      if (url === "http://test/files/photos") {
        offers.push(JSON.parse((init.body as FormData).get("refresh") as string));
        const fresh = { tags: ["Album/1"], etag: "2" };
        const refreshed = [{ index: 0, data: 11, fresh }];
        return json({ type: "ok", data: "id", change, refreshed });
      }
      reads.push(new URL(url).pathname.split("/").at(-1)!);
      return json({ type: "ok", data: 10, fresh: { tags: ["Album/1"], etag: "1" } });
    });
    const client = createClient<Procedures>({
      context: { keys: { uploadKey: { http: "x-upload-key", secret: true } }, procedures: [] },
      singleFlight: { queries: [["album"]], mutations: [] },
      transport: httpTransport({ url: "http://test/rpc" }),
    });
    const api = withContext(
      createTanstackQueryUtils(client, { freshness: freshness({ singleFlight: { maxReads: 4 } }) }),
      { uploadKey: { id: "ada", value: () => "k" } },
    );
    const qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });
    const album = new QueryObserver(qc, api.album.queryOptions({ input: 1 }));
    const stop = album.subscribe(() => {});
    await vi.waitFor(() => expect(album.getCurrentResult().data).toBe(10));
    const options = uploadMutationOptions(api, photos, {
      baseUrl: "http://test",
      singleFlight: true,
    });
    await new MutationObserver(qc, options).mutate(variables);
    expect(album.getCurrentResult().data).toBe(11);
    expect(reads).toEqual(["album"]);
    expect(offers).toEqual([
      { refresh: [{ path: ["album"], input: 1, etag: "1", tags: ["Album/1"] }], maxReads: 4 },
    ]);
    stop();
    qc.clear();
  });

  it("resumes a paused upload as the identity that started it", async () => {
    const { qc, uploads, options } = setup(true, () => json({ type: "ok", data: "id" }));
    onlineManager.setOnline(false);
    const upload = new MutationObserver(qc, options("ada"));
    const settled = upload.mutate(variables);
    await vi.waitFor(() => expect(upload.getCurrentResult().isPaused).toBe(true));
    // The component renders again for the next user before the network returns.
    upload.setOptions(options("bob"));
    onlineManager.setOnline(true);
    await qc.resumePausedMutations();
    expect(await settled).toBe("id");
    await new MutationObserver(qc, options("bob")).mutate(variables);
    expect(uploads.map((headers) => headers.get("x-upload-key"))).toEqual(["key-ada", "key-bob"]);
  });

  it("rejects same-key paused upload replacements that change baseUrl or credentials and snapshots caller headers", async () => {
    const requests: {
      url: string;
      credentials: RequestCredentials | undefined;
      tag: string | null;
    }[] = [];
    vi.stubGlobal("fetch", async (url: string, init: RequestInit) => {
      requests.push({
        url,
        credentials: init.credentials,
        tag: new Headers(init.headers).get("x-tag"),
      });
      return json({ type: "ok", data: "id" });
    });
    const client = createClient<Procedures>({
      context: { keys: { uploadKey: { http: "x-upload-key", secret: true } }, procedures: [] },
      transport: httpTransport({ url: "http://one/rpc" }),
    });
    const rawBound = withContext(client, { uploadKey: { id: "ada", value: () => "k" } });
    // @ts-expect-error raw clients are rejected at compile time by uploadMutationOptions
    const rejectRaw = () => uploadMutationOptions(rawBound, photos);
    expect(rejectRaw).toBeTypeOf("function");

    const api = withContext(createTanstackQueryUtils(client, { freshness: freshness() }), {
      uploadKey: { id: "ada", value: () => "k" },
    });
    const qc = new QueryClient();

    // Changing baseUrl or credentials on the same mutation key refuses to resume.
    for (const replacement of [
      { baseUrl: "http://two", credentials: "omit" as const },
      { baseUrl: "http://one", credentials: "include" as const },
    ]) {
      onlineManager.setOnline(false);
      const obs = new MutationObserver(
        qc,
        uploadMutationOptions(api, photos, { baseUrl: "http://one", credentials: "omit" }),
      );
      const settled = obs.mutate(variables);
      await vi.waitFor(() => expect(obs.getCurrentResult().isPaused).toBe(true));
      obs.setOptions(uploadMutationOptions(api, photos, replacement));
      onlineManager.setOnline(true);
      await qc.resumePausedMutations();
      await expect(settled).rejects.toMatchObject({ write: "rejected" });
    }
    expect(requests).toEqual([]);

    // Mutating the caller's headers object after issuing options does not alter the resumed upload.
    onlineManager.setOnline(false);
    const mutableHeaders = { "x-tag": "original" };
    const obs = new MutationObserver(
      qc,
      uploadMutationOptions(api, photos, {
        baseUrl: "http://one",
        credentials: "omit",
        headers: mutableHeaders,
      }),
    );
    const settled = obs.mutate(variables);
    await vi.waitFor(() => expect(obs.getCurrentResult().isPaused).toBe(true));
    mutableHeaders["x-tag"] = "mutated";
    onlineManager.setOnline(true);
    await qc.resumePausedMutations();
    expect(await settled).toBe("id");
    expect(requests).toEqual([
      { url: "http://one/files/photos", credentials: "omit", tag: "original" },
    ]);
    qc.clear();
  });

  it("decodes single-flight upload refresh slots (single + infinite pages) and drops malformed slots", async () => {
    type CodecProcs = {
      count: { kind: "query"; input: null; output: string; error: never };
      feed: {
        kind: "query";
        input: { cursor: number | null };
        output: { items: string[]; next: number | null };
        error: never;
        cursor: { field: "cursor"; next: readonly ["next"]; initial: "null"; nextOptional: false };
      };
    } & RouteContext<{ uploadKey: "secret" }>;

    let uploadCall = 0;
    let countFetches = 0;
    vi.stubGlobal("fetch", async (url: string, init: RequestInit) => {
      if (url === "http://test/files/photos") {
        uploadCall++;
        const offered = JSON.parse((init.body as FormData).get("refresh") as string) as {
          refresh: { path: string[] }[];
        };
        const countIdx = offered.refresh.findIndex((r) => r.path[0] === "count");
        const feedIdx = offered.refresh.findIndex((r) => r.path[0] === "feed");
        const fresh = {
          scope: "s1",
          rev: `e1:${uploadCall}`,
          tags: ["Album/1"],
          etag: `v${uploadCall}`,
        };
        const refreshed =
          uploadCall === 1
            ? [
                { index: countIdx, data: "11", fresh },
                {
                  index: feedIdx,
                  pages: [{ data: { items: ["101", "102"], next: null }, etag: "p1" }],
                  fresh,
                },
              ]
            : [
                // Malformed u64 string must drop this slot and trigger normal refetch without failing the upload.
                { index: countIdx, data: "not-a-bigint", fresh },
              ];
        return json({
          type: "ok",
          data: `id-${uploadCall}`,
          change: {
            scope: "s1",
            from: `e1:${uploadCall - 1}`,
            rev: `e1:${uploadCall}`,
            tags: ["Album/1"],
            evict: [],
          },
          refreshed,
        });
      }
      const name = new URL(url).pathname.split("/").at(-1)!;
      if (name === "count") {
        countFetches++;
        return json({
          type: "ok",
          data: countFetches === 1 ? "10" : "12",
          fresh: {
            scope: "s1",
            rev: `e1:${uploadCall}`,
            tags: ["Album/1"],
            etag: `c${countFetches}`,
          },
        });
      }
      return json({
        type: "ok",
        data: { items: ["100"], next: null },
        fresh: { scope: "s1", rev: "e1:0", tags: ["Album/1"], etag: "p0" },
      });
    });

    const client = createClient<
      CodecProcs,
      {
        count: { output: typeof u64 };
        feed: {
          output: {
            decode: (wire: { items: string[]; next: number | null }) => {
              items: bigint[];
              next: number | null;
            };
          };
        };
      }
    >({
      context: { keys: { uploadKey: { http: "x-upload-key", secret: true } }, procedures: [] },
      features: { freshness: true },
      cursors: [
        [["feed"], { field: "cursor", next: ["next"], initial: "null", nextOptional: false }],
      ],
      singleFlight: { queries: [["count"], ["feed"]], mutations: [] },
      freshness: {
        queries: [
          { path: ["count"], reads: ["Album/1"] },
          { path: ["feed"], reads: ["Album/1"], paginated: true },
        ],
      },
      codecs: {
        count: { output: u64 },
        feed: {
          output: {
            decode: (wire) => ({ items: wire.items.map(u64.decode), next: wire.next }),
          },
        },
      },
      transport: httpTransport({ url: "http://test/rpc" }),
    });
    const api = withContext(
      createTanstackQueryUtils(client, { freshness: freshness({ singleFlight: true }) }),
      { uploadKey: { id: "ada", value: () => "k" } },
    );
    const qc = new QueryClient({
      defaultOptions: { queries: { staleTime: Infinity, retry: false } },
    });
    const countObs = new QueryObserver(qc, api.count.queryOptions());
    const feedObs = new InfiniteQueryObserver(qc, api.feed.infiniteQueryOptions() as never);
    const stopCount = countObs.subscribe(() => {});
    const stopFeed = feedObs.subscribe(() => {});
    await vi.waitFor(() => {
      expect(countObs.getCurrentResult().data).toBe(10n);
      expect(feedObs.getCurrentResult().data).toEqual({
        pages: [{ items: [100n], next: null }],
        pageParams: [null],
      });
    });

    const options = uploadMutationOptions(api, photos, {
      baseUrl: "http://test",
      singleFlight: true,
    });
    await new MutationObserver(qc, options).mutate(variables);
    expect(countObs.getCurrentResult().data).toBe(11n);
    expect(feedObs.getCurrentResult().data).toEqual({
      pages: [{ items: [101n, 102n], next: null }],
      pageParams: [null],
    });
    expect(countFetches).toBe(1);

    // Second upload returns a malformed count slot; error is reported, slot is dropped, and refetch recovers `12n`.
    const reportErr = vi.fn();
    vi.stubGlobal("reportError", reportErr);
    expect(await new MutationObserver(qc, options).mutate(variables)).toBe("id-2");
    expect(countObs.getCurrentResult().data).toBe(12n);
    expect(countFetches).toBe(2);
    expect(reportErr).toHaveBeenCalled();
    stopCount();
    stopFeed();
    qc.clear();
  });
});

describe("receipts of writes that TanStack Query did not run", () => {
  it("reconciles an imperative upload with the cache", async () => {
    const { qc, reads, watch, as } = setup(true, () =>
      json({ type: "ok", data: "id", change: { tags: ["Album"] } }),
    );
    const stop = await watch();
    const upload = createUpload(as("ada"), photos, { baseUrl: "http://test" });
    const { change } = await upload.execute(variables.meta, variables.file);
    await reconcileChange(qc, as("ada"), change!);
    expect([reads, qc.isFetching()]).toEqual([["album"], 0]);
    await reconcileChange(qc, as("ada"), { tags: [], evict: ["Album/1"] });
    expect(qc.getQueryData(as("ada").album.queryKey({ input: 1 }))).toBeUndefined();
    await vi.waitFor(() => expect(reads).toEqual(["album", "album"]));
    stop();
    const plain = createTanstackQueryUtils(
      createClient({ transport: httpTransport({ url: "/" }) }),
    );
    await expect(reconcileChange(qc, plain, change!)).rejects.toThrow(/freshness: freshness\(\)/);
  });

  it("reconcileChange awaits its refetch even while an unrelated local write is in flight or when a live feed already started it", async () => {
    let albumFetches = 0;
    const mutationGate = Promise.withResolvers<Response>();
    let refetchGate = Promise.withResolvers<Response>();
    vi.stubGlobal("fetch", async (url: string) => {
      const name = new URL(url).pathname.split("/").at(-1)!;
      if (name === "touch") return mutationGate.promise;
      albumFetches++;
      if (albumFetches === 1) {
        return json({
          type: "ok",
          data: 1,
          fresh: { scope: "s1", rev: "e1:0", tags: ["Album/1"], etag: "v1" },
        });
      }
      return refetchGate.promise;
    });
    const client = createClient<Procedures>({
      context: { keys: { uploadKey: { http: "x-upload-key", secret: true } }, procedures: [] },
      features: { freshness: true },
      freshness: { queries: [{ path: ["album"], reads: ["Album/1"] }] },
      transport: httpTransport({ url: "http://test/rpc" }),
    });
    const api = withContext(createTanstackQueryUtils(client, { freshness: freshness() }), {
      uploadKey: { id: "ada", value: () => "k" },
    });
    const qc = new QueryClient({
      defaultOptions: { queries: { staleTime: Infinity, retry: false } },
    });
    const obs = new QueryObserver(qc, api.album.queryOptions({ input: 1 }));
    const stop = obs.subscribe(() => {});
    await vi.waitFor(() => expect(obs.getCurrentResult().data).toBe(1));

    // Case 1: unrelated local mutation is in flight when reconcileChange() is called.
    const inFlightMut = new MutationObserver(qc, api.touch.mutationOptions()).mutate("unrelated");
    await vi.waitFor(() => expect(qc.isMutating()).toBe(1));
    let reconciled1 = false;
    const p1 = reconcileChange(qc, api, {
      scope: "s1",
      from: "e1:0",
      rev: "e1:1",
      tags: ["Album/1"],
      evict: [],
    }).then(() => {
      reconciled1 = true;
      return undefined;
    });
    await vi.waitFor(() => expect(albumFetches).toBe(2));
    expect(reconciled1).toBe(false);
    refetchGate.resolve(
      json({
        type: "ok",
        data: 2,
        fresh: { scope: "s1", rev: "e1:1", tags: ["Album/1"], etag: "v2" },
      }),
    );
    await p1;
    expect(reconciled1).toBe(true);
    expect(obs.getCurrentResult().data).toBe(2);
    mutationGate.resolve(json({ type: "ok", data: null }));
    await inFlightMut;

    // Case 2: live change feed already received e1:2 and its refetch is still pending.
    refetchGate = Promise.withResolvers<Response>();
    const change2 = {
      scope: "s1",
      from: "e1:1",
      rev: "e1:2",
      tags: ["Album/1"],
      evict: [] as string[],
    };
    const { clientRuntime } = await import("@rspc/client");
    const feedPromise = applyChangeFeedEvent(qc, clientRuntime(client), ["rspc"], {
      type: "change",
      event: change2,
    });
    await vi.waitFor(() => expect(albumFetches).toBe(3));
    let reconciled2 = false;
    const p2 = reconcileChange(qc, api, change2).then(() => {
      reconciled2 = true;
      return undefined;
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(reconciled2).toBe(false);
    refetchGate.resolve(
      json({
        type: "ok",
        data: 3,
        fresh: { scope: "s1", rev: "e1:2", tags: ["Album/1"], etag: "v3" },
      }),
    );
    await Promise.all([p2, feedPromise]);
    expect(reconciled2).toBe(true);
    expect(obs.getCurrentResult().data).toBe(3);
    stop();
    qc.clear();
  });
});

describe("write certainty on stock TanStack Query", () => {
  it("relies on one context object per mutation, shared by all of its attempts", async () => {
    // If this fails after an upgrade, `mutation.ts` can no longer tell retries apart.
    const qc = new QueryClient();
    const seen: unknown[] = [];
    const run = () =>
      new MutationObserver(qc, {
        retry: 1,
        retryDelay: 0,
        mutationFn: (_: void, ctx) => {
          seen.push(ctx);
          return Promise.reject(new Error("no"));
        },
      })
        .mutate()
        .catch(() => {});
    await run();
    await run();
    expect(seen).toHaveLength(4);
    expect([seen[0] === seen[1], seen[1] === seen[2], seen[2] === seen[3]]).toEqual([
      true,
      false,
      true,
    ]);
  });

  it("keeps each of two identical writes on its own history when their retries cross", async () => {
    const { qc, as } = setup(true, () => json({}));
    const replies: PromiseWithResolvers<Response>[] = [];
    vi.stubGlobal("fetch", () => {
      const reply = Promise.withResolvers<Response>();
      replies.push(reply);
      return reply.promise;
    });
    const refused = () => json({ type: "failure", code: "Unavailable", message: "" }, 503);
    const delays = [20, 0];
    const start = (i: number) =>
      new MutationObserver(qc, {
        ...as("ada").touch.mutationOptions(),
        retry: 1,
        retryDelay: delays[i],
      })
        .mutate("same")
        .catch((error) => error.write);
    const writes = [start(0), start(1)];
    await vi.waitFor(() => expect(replies).toHaveLength(2));
    // The first may have written. The second certainly has not, and retries first.
    replies[0].reject(new TypeError("lost"));
    replies[1].resolve(refused());
    await vi.waitFor(() => expect(replies).toHaveLength(4));
    replies[2].resolve(refused());
    replies[3].resolve(refused());
    expect(await Promise.all(writes)).toEqual(["unknown", "rejected"]);
  });

  it("does not claim that a restored write never ran", async () => {
    const { qc, as } = setup(true, () => json({}));
    const options = as("ada").touch.mutationOptions();
    for (const [failureCount, write] of [
      [0, "rejected"],
      [1, "unknown"],
    ] as const) {
      const old = new QueryClient();
      old.getMutationCache().build(old, options, {
        context: undefined,
        data: undefined,
        error: null,
        failureCount,
        failureReason: null,
        isPaused: true,
        status: "pending",
        variables: "same",
        submittedAt: 1,
      } as never);
      const restored = new QueryClient();
      hydrate(restored, JSON.parse(JSON.stringify(dehydrate(old))));
      const [mutation] = restored.getMutationCache().getAll();
      mutation.setOptions({ ...mutation.options, mutationFn: options.mutationFn as never });
      await expect(mutation.continue()).rejects.toMatchObject({ write });
    }
    qc.clear();
  });
});
