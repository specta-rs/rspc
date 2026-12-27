import { afterEach, describe, expect, expectTypeOf, it, vi } from "vitest";

import {
  type Client,
  clientRuntime,
  createClient,
  createUpload,
  type FetchLike,
  type FileRoute,
  httpTransport,
  type HasSubscriptions,
  type OperationManifest,
  type RouteContext,
  type RouterContextBindings,
  type SubscriptionCapableTransport,
  withContext,
} from "./index";

type Photo = {
  kind: "upload";
  input: { album: number };
  output: string;
  error: "UnknownAlbum";
  middlewareError: "Expired";
  context: { uploadKey: "secret" };
};
const photos = {
  kind: "upload",
  path: "/files/photos",
  maxBytes: 1024,
  context: { uploadKey: { header: "x-upload-key", required: true, secret: true } },
} as FileRoute<Photo>;

/** What the exporter writes when one plan covers the router and a file route with its own key. */
type Procedures = {
  ping: { kind: "query"; input: null; output: string; error: never; context: { user: "public" } };
  create: { kind: "mutation"; input: string; output: number; error: never };
} & RouteContext<{ uploadKey: "secret" }>;
const rpc = {
  contractHash: "v1-a",
  httpPlanHash: "http-v1-b",
  context: {
    keys: {
      uploadKey: { http: "x-upload-key", secret: true },
      user: { http: "x-user", secret: false },
    },
    procedures: [[["ping"], { user: true }]],
  },
} as const;

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
const api = (fetch?: FetchLike) =>
  createClient<Procedures>({ ...rpc, transport: httpTransport({ url: "/rpc", fetch }) });
const uploadKey = { id: "key-1", value: () => "k3y" };

afterEach(() => vi.unstubAllGlobals());

describe("context keys that only a file route declares", () => {
  it("binds them like any other key, in the type and at run time", async () => {
    type Bindings = RouterContextBindings<Procedures>;
    expectTypeOf<keyof Bindings>().toEqualTypeOf<"uploadKey" | "user">();
    expectTypeOf<HasSubscriptions<Procedures>>().toEqualTypeOf<false>();
    // @ts-expect-error A secret needs a public ID.
    expect(() => withContext(api(), { uploadKey: "k3y" })).toThrow("secret");
    // @ts-expect-error No procedure and no file route declares this key.
    expect(() => withContext(api(), { nope: "x" })).toThrow("Unknown context");
    // @ts-expect-error The route needs a key this view does not have.
    const unbound = createUpload<Photo, unknown>(api(), photos);
    await expect(unbound({ album: 1 }, new Blob())).rejects.toMatchObject({ key: "uploadKey" });

    const fetch = vi.fn(async (_url: string, _init: RequestInit) =>
      json({ type: "ok", data: "id" }),
    );
    vi.stubGlobal("fetch", fetch);
    const view = withContext(api(), { uploadKey, user: "ada" });
    expect(await createUpload(view, photos)({ album: 1 }, new Blob(["x"]))).toBe("id");
    const headers = fetch.mock.calls[0][1].headers as Headers;
    expect(headers.get("x-upload-key")).toBe("k3y");
    // The route does not declare `user`, so it is not sent.
    expect(headers.has("x-user")).toBe(false);
  });

  it("reads them from a manifest too, and exposes the HTTP digest", () => {
    const manifest = {
      schemaVersion: 3,
      contractHash: "v1-a",
      httpPlanHash: "http-v1-b",
      operations: [],
      routeContext: [{ key: "uploadKey", http: "x-upload-key", secret: true }],
    } as OperationManifest<Procedures>;
    const client = createClient({ manifest, transport: httpTransport({ url: "/rpc" }) });
    const view: Client<Procedures, { uploadKey: typeof uploadKey }, any> = withContext(client, {
      uploadKey,
    }) as never;
    expect(clientRuntime(view).context.bound.ids).toEqual({ uploadKey: "key-1" });
    expect(clientRuntime(view).httpPlanHash).toBe("http-v1-b");
    expect(clientRuntime(api()).httpPlanHash).toBe("http-v1-b");
  });
});

describe("upload outcomes", () => {
  const upload = createUpload(withContext(api(), { uploadKey }), photos);
  const run = async (reply: () => Response | Promise<Response>, signal?: AbortSignal) => {
    vi.stubGlobal("fetch", vi.fn(reply));
    return upload.outcome({ album: 1 }, new Blob(["x"]), { signal });
  };

  it("acknowledges with the receipt of what changed", async () => {
    const change = { tags: ["Photos"], evict: [] };
    const outcome = await run(() => json({ type: "ok", data: "id", change }));
    expect(outcome).toEqual({
      write: "acknowledged",
      result: { data: "id", refreshed: [], change },
    });
    expect(await upload.execute({ album: 1 }, new Blob())).toEqual({
      data: "id",
      refreshed: [],
      change,
    });
    if (outcome.write === "acknowledged") {
      expectTypeOf(outcome.result.data).toEqualTypeOf<string>();
    } else if (outcome.failure.kind === "domain") {
      expectTypeOf(outcome.failure.error).toEqualTypeOf<"UnknownAlbum">();
    }
  });

  it("tells a refused upload from one that may have been stored", async () => {
    const failure = (code: string, status: number) =>
      json({ type: "failure", code, message: "" }, status);
    for (const [reply, write] of [
      // The server decides these before it calls commit.
      [() => failure("PayloadTooLarge", 413), "rejected"],
      [() => failure("Forbidden", 403), "rejected"],
      [() => failure("UnsupportedMediaType", 415), "rejected"],
      [() => failure("Timeout", 504), "unknown"],
      [() => failure("Internal", 500), "unknown"],
      [() => json({ type: "error", error: "UnknownAlbum" }, 422), "unknown"],
      [() => Promise.reject(new TypeError("connection lost")), "unknown"],
      [() => new Response("<html>", { status: 502 }), "unknown"],
    ] as const) {
      expect(await run(reply)).toMatchObject({ write });
    }
    const signal = AbortSignal.abort(new Error("stop"));
    expect(await run(() => json({}), signal)).toEqual({
      write: "rejected",
      failure: { kind: "cancelled", cause: signal.reason },
    });
    expect(fetch).not.toHaveBeenCalled();
  });

  it("settles without rejecting and keeps the change of an upload that failed after its commit", async () => {
    const change = { tags: ["Photos"], evict: [] };
    vi.stubGlobal("fetch", async () => json({ type: "error", error: "UnknownAlbum", change }, 422));
    const attempt = await upload.attempt({ album: 1 }, new Blob());
    expect(attempt).toMatchObject({ ok: false, change, unanswered: false });
    expect(attempt.ok ? undefined : attempt.error.write).toBe("unknown");
  });

  it("offers reads next to the metadata and returns the refreshed ones", async () => {
    const forms: FormData[] = [];
    const count = { path: ["count"], input: null, tags: ["Photos"] };
    vi.stubGlobal("fetch", async (_url: string, init: RequestInit) => {
      forms.push(init.body as FormData);
      const refreshed = [{ index: 0, data: 3 }];
      return json({ type: "ok", data: "id", change: { tags: ["Photos"] }, refreshed });
    });
    // The same query twice is one offer that answers both.
    const result = await upload.execute({ album: 1 }, new Blob(), {
      refresh: [count, count],
      maxReads: 2,
    });
    expect(result.refreshed).toEqual([
      { index: 0, data: 3 },
      { index: 1, data: 3 },
    ]);
    // The server parses the parts in this order.
    expect([...forms[0].keys()]).toEqual(["meta", "refresh", "file"]);
    expect(JSON.parse(forms[0].get("refresh") as string)).toEqual({
      refresh: [count],
      maxReads: 2,
    });
    await upload({ album: 1 }, new Blob());
    expect([...forms[1].keys()]).toEqual(["meta", "file"]);
  });
});

describe("custom transports", () => {
  type Live = {
    ticks: { kind: "subscription"; input: number; output: number; error: never };
    add: { kind: "mutation"; input: number; output: number; error: never };
  };

  it("plugs any duplex channel into calls, subscriptions and iterators", async () => {
    // Stands in for a WebSocket or a worker port: numbered requests one way, frames the other.
    type Message = { id: number; path?: string; input?: unknown; stop?: true };
    const listeners = new Map<number, (frame: unknown) => void>();
    const stopped: number[] = [];
    const channel = {
      send({ id, path, input, stop }: Message) {
        if (stop) return void stopped.push(id);
        const reply = (frame: unknown) => queueMicrotask(() => listeners.get(id)?.(frame));
        if (path === "add") return reply({ type: "ok", data: Number(input) + 1 });
        for (let n = 0; n < Number(input); n++) reply({ type: "ok", data: n });
        reply({ type: "done" });
      },
    };
    let nextId = 0;
    const open = (path: readonly string[], input: unknown, onFrame: (frame: any) => void) => {
      const id = nextId++;
      listeners.set(id, onFrame);
      channel.send({ id, path: path.join("."), input });
      return { unsubscribe: () => listeners.delete(id) && channel.send({ id, stop: true }) };
    };
    const call = (path: readonly string[], input: unknown) =>
      new Promise<unknown>((resolve) => open(path, input, (frame) => resolve(frame.data)));
    const transport: SubscriptionCapableTransport = {
      query: call,
      mutation: async (path, input) => ({ data: await call(path, input), refreshed: [] }),
      subscription(path, input, opts) {
        const sub = open(path, input, (frame) =>
          frame.type === "done" ? opts?.onComplete?.() : opts?.onData?.(frame.data),
        );
        opts?.onStarted?.();
        return sub;
      },
    };
    // The type alone makes `subscribe` and `iterate` available.
    const client = createClient<Live>({ transport });
    expect(await client.add.mutate(41)).toBe(42);

    const seen: number[] = [];
    await new Promise<void>((onComplete) => {
      client.ticks.subscribe(3, { onData: (n) => seen.push(n), onComplete });
    });
    expect(seen).toEqual([0, 1, 2]);

    const pulled: number[] = [];
    for await (const n of client.ticks.iterate(5)) {
      pulled.push(n);
      if (n === 1) break;
    }
    expect(pulled).toEqual([0, 1]);
    expect(stopped).toContain(2);
  });
});
