import { describe, expect, expectTypeOf, it, vi } from "vitest";

import { manifest, type Procedures, request, response } from "../test/operations";
import {
  type ContextHeaderValue,
  clientRuntime,
  contextHeader,
  createClient,
  type FetchLike,
  type HttpTransportOptions,
  httpTransport,
  isRspcError,
  type ProcedureCodecs,
  reportCallbackError,
  RspcDomainError,
  RspcError,
  RspcFrameworkError,
  RspcMiddlewareError,
  RspcTransportError,
  u64,
  withContext,
  type TransportSubscriptionOptions,
} from "./index";
import { subscriptions } from "./sse";

type AppError = { code: "NotFound"; detail: { id: number } } | { code: "EmptyName" };

type Route<Kind, Input, Output> = {
  kind: Kind;
  input: Input;
  output: Output;
  error: AppError;
};

type TestProcedures = {
  search: Route<"query", string, string>;
  version: Route<"query", null, string>;
  "space key": Route<"query", null, string>;
  users: {
    get: Route<"query", { id: number } | null, { id: number; name: string } | null>;
    create: Route<"mutation", { name: string }, { id: number; name: string }>;
  };
  events: {
    ticks: Route<"subscription", number, string>;
    ping: Route<"subscription", null, string>;
  };
};

function testClient(
  options: Omit<HttpTransportOptions, "url" | "subscriptions"> & {
    subscriptionMethod?: "GET" | "POST";
    maxSseBufferSize?: number;
  },
) {
  const { subscriptionMethod, maxSseBufferSize, ...rest } = options;
  return createClient<TestProcedures>({
    transport: httpTransport({
      url: "/rspc",
      ...rest,
      subscriptions: subscriptions({ method: subscriptionMethod, maxSseBufferSize }),
    }),
  });
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(typeof body === "string" ? body : JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function sseResponse(
  chunks: Uint8Array[],
  options?: {
    status?: number;
    contentType?: string;
    onCancel?: () => void;
    onPull?: (index: number) => void | Promise<void>;
  },
): Response {
  let idx = 0;
  const stream = new ReadableStream<Uint8Array>({
    async pull(controller) {
      if (idx < chunks.length) {
        await options?.onPull?.(idx);
        controller.enqueue(chunks[idx++]);
      } else {
        controller.close();
      }
    },
    cancel() {
      options?.onCancel?.();
    },
  });

  return new Response(stream, {
    status: options?.status ?? 200,
    headers: {
      "Content-Type": options?.contentType ?? "text/event-stream",
    },
  });
}

function splitOneByteAtATime(text: string): Uint8Array[] {
  const bytes = new TextEncoder().encode(text);
  const out: Uint8Array[] = [];
  for (let i = 0; i < bytes.length; i++) {
    out.push(bytes.subarray(i, i + 1));
  }
  return out;
}

describe("CLIENT-01: URL construction, methods, inputs, headers", () => {
  it("omits ?input= on GET for null/undefined and encodes JSON otherwise", async () => {
    const calls: Array<{ url: string; init: RequestInit | undefined }> = [];
    const mockFetch: FetchLike = async (input, init) => {
      calls.push({ url: input, init });
      return jsonResponse({ type: "ok", data: "ok" });
    };

    const client = createClient<TestProcedures>({
      transport: httpTransport({
        url: "https://api.example.com/rspc/",
        fetch: mockFetch,
        subscriptions: subscriptions(),
      }),
    });

    await client.version.query();
    await client.version.query(null);
    await client["space key"].query();
    await client.users.get.query({ id: 42 });

    expect(calls[0].url).toBe("https://api.example.com/rspc/version");
    expect(calls[0].init?.method).toBe("GET");
    expect(calls[1].url).toBe("https://api.example.com/rspc/version");
    expect(calls[2].url).toBe("https://api.example.com/rspc/space%20key");
    expect(calls[3].url).toBe(
      `https://api.example.com/rspc/users.get?input=${encodeURIComponent('{"id":42}')}`,
    );
  });

  it("sends POST with Content-Type: application/json and JSON body for mutations and POST queries", async () => {
    const calls: Array<{
      url: string;
      method?: string;
      ct: string | null;
      body: unknown;
    }> = [];
    const mockFetch: FetchLike = async (input, init) => {
      const headers = new Headers(init?.headers);
      calls.push({
        url: input,
        method: init?.method,
        ct: headers.get("content-type"),
        body: init?.body,
      });
      return jsonResponse({ type: "ok", data: { id: 1, name: "Ada" } });
    };

    const client = testClient({
      fetch: mockFetch,
      headers: async () => ({ Authorization: "Bearer tok" }),
    });

    await client.users.create.mutate({ name: "Ada" });
    await client.version.query(undefined, { method: "POST" });

    expect(calls[0]).toEqual({
      url: "/rspc/users.create",
      method: "POST",
      ct: "application/json",
      body: '{"input":{"name":"Ada"}}',
    });
    expect(calls[1]).toEqual({
      url: "/rspc/version",
      method: "POST",
      ct: "application/json",
      body: '{"input":null}',
    });
  });

  it("merges async transport headers with per-call headers and forces application/json on POST", async () => {
    let seenHeaders: Headers | undefined;
    const mockFetch: FetchLike = async (_input, init) => {
      seenHeaders = new Headers(init?.headers);
      return jsonResponse({ type: "ok", data: { id: 1, name: "Ada" } });
    };

    const client = testClient({
      fetch: mockFetch,
      headers: async () => ({
        "X-Shared": "from-transport",
        "X-Override": "old",
        "Content-Type": "text/plain",
      }),
    });

    await client.users.create.mutate(
      { name: "Ada" },
      { headers: { "X-Override": "new", "X-Call": "yes" } },
    );

    expect(seenHeaders?.get("x-shared")).toBe("from-transport");
    expect(seenHeaders?.get("x-override")).toBe("new");
    expect(seenHeaders?.get("x-call")).toBe("yes");
    expect(seenHeaders?.get("content-type")).toBe("application/json");
  });
});

describe("CLIENT-04 / CLIENT-05 / CLIENT-06: Error discrimination and envelope validation", () => {
  it("throws RspcDomainError on error envelope regardless of HTTP status", async () => {
    const mockFetch: FetchLike = async () =>
      jsonResponse({ type: "error", error: { code: "EmptyName" } }, 422);

    const client = testClient({ fetch: mockFetch });

    await expect(client.users.create.mutate({ name: "" })).rejects.toSatisfy((err: unknown) => {
      expect(err).toBeInstanceOf(Error);
      expect(err).toBeInstanceOf(RspcError);
      expect(err).toBeInstanceOf(RspcDomainError);
      expect(isRspcError(err)).toBe(true);
      if (isRspcError<AppError>(err) && err.kind === "domain") {
        expect(err.error).toEqual({ code: "EmptyName" });
        expect(err.status).toBe(422);
        return true;
      }
      return false;
    });
  });

  it("throws RspcFrameworkError and preserves unknown future codes (CLIENT-06)", async () => {
    const mockFetch: FetchLike = async () =>
      jsonResponse({ type: "failure", code: "RateLimited", message: "slow down" }, 429);

    const client = testClient({ fetch: mockFetch });

    try {
      await client.version.query();
      expect.unreachable("should have thrown");
    } catch (err) {
      expect(err).toBeInstanceOf(RspcError);
      expect(err).toBeInstanceOf(RspcFrameworkError);
      if (isRspcError(err) && err.kind === "framework") {
        expect(err.code).toBe("RateLimited");
        expect(err.message).toBe("slow down");
        expect(err.status).toBe(429);
      } else {
        expect.unreachable("expected framework error");
      }
    }
  });

  it("throws RspcTransportError for HTML proxy pages, invalid envelopes, done outside stream, and fetch rejection", async () => {
    const badBodies: Array<{ body: string; status: number }> = [
      { body: "<html>502 Bad Gateway</html>", status: 502 },
      { body: "null", status: 200 },
      { body: '{"input":null}', status: 200 },
      { body: "[]", status: 200 },
      { body: '{"type":"ok"}', status: 200 },
      { body: '{"type":"error"}', status: 422 },
      { body: '{"type":"failure","code":"Internal"}', status: 500 },
      { body: '{"type":"done"}', status: 200 },
      { body: '{"type":"mystery"}', status: 200 },
    ];

    for (const { body, status } of badBodies) {
      const client = testClient({
        fetch: async () => new Response(body, { status }),
      });

      try {
        await client.version.query();
        expect.unreachable(`body ${body} should fail`);
      } catch (err) {
        expect(err).toBeInstanceOf(RspcTransportError);
        if (isRspcError(err) && err.kind === "transport") {
          expect(err.status).toBe(status);
        } else {
          expect.unreachable("expected transport error");
        }
      }
    }

    const networkErr = new TypeError("Failed to fetch");
    const netClient = createClient<TestProcedures>({
      transport: httpTransport({
        url: "/rspc",
        fetch: async () => {
          throw networkErr;
        },
        subscriptions: subscriptions(),
      }),
    });

    try {
      await netClient.version.query();
      expect.unreachable("should reject");
    } catch (err) {
      expect(err).toBeInstanceOf(RspcTransportError);
      if (isRspcError(err) && err.kind === "transport") {
        expect(err.cause).toBe(networkErr);
        expect(err.status).toBeUndefined();
      }
    }
  });

  it("follows CLIENT-05: envelope decides kind even with mismatched HTTP status", async () => {
    const client = testClient({
      fetch: async () => jsonResponse({ type: "ok", data: "weird-500" }, 500),
    });
    expect(await client.version.query()).toBe("weird-500");
  });
});

describe("subscription iterate", () => {
  const encode = (wire: string) => new TextEncoder().encode(wire);
  const item = (value: string) => `data: {"type":"ok","data":"${value}"}\n\n`;

  it("rejects invalid queue limits before setup", () => {
    const client = testClient({ fetch: vi.fn() });
    for (const capacity of [0, -1, 0.5, Infinity, NaN])
      expect(() => client.events.ping.iterate(null, { capacity })).toThrow(RangeError);
  });

  it("reads one large chunk without filling the push queue or decoding past done", async () => {
    const values = Array.from({ length: 2048 }, (_, i) => String(i));
    const chunk = encode(`${values.map(item).join("")}data: {"type":"done"}\n\nx`);
    chunk[chunk.length - 1] = 0xff;
    const client = testClient({ fetch: async () => sseResponse([chunk]) });
    const stream = client.events.ticks.iterate(2048, { capacity: 1 });
    expectTypeOf(stream).toExtend<AsyncIterableIterator<string, void>>();
    expect(await Array.fromAsync(stream)).toEqual(values);
  });

  it("pauses body reads for a slow consumer and cancels once on break", async () => {
    const cancel = vi.fn();
    const pull = vi.fn((c: ReadableStreamDefaultController<Uint8Array>) => {
      c.enqueue(encode(item("one")));
    });
    const body = new ReadableStream({ pull, cancel }, { highWaterMark: 0 });
    const fetch = vi.fn(
      async () =>
        new Response(body, {
          headers: { "content-type": "text/event-stream" },
        }),
    );
    const controller = new AbortController();
    const stream = testClient({ fetch }).events.ping.iterate(null, {
      signal: controller.signal,
    });
    expect(fetch).not.toHaveBeenCalled();
    for await (const value of stream) {
      expect(value).toBe("one");
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(pull).toHaveBeenCalledOnce();
      break;
    }
    controller.abort();
    expect(cancel).toHaveBeenCalledOnce();
    expect(body.locked).toBe(false);
    expect((await stream.next()).done).toBe(true);
  });

  it("aborts pending reads and ignores later data", async () => {
    const controller = new AbortController();
    const cancel = vi.fn();
    const body = new ReadableStream({
      start(c) {
        c.enqueue(encode(item("one")));
      },
      cancel,
    });
    const client = testClient({
      fetch: async () =>
        new Response(body, {
          headers: { "content-type": "text/event-stream" },
        }),
    });
    const stream = client.events.ping.iterate(null, {
      signal: controller.signal,
    });
    await stream.next();
    const pending = Promise.all([stream.next(), stream.next()]);
    controller.abort();
    await expect(pending).resolves.toEqual([{ done: true }, { done: true }]);
    expect(cancel).toHaveBeenCalledOnce();
    expect(body.locked).toBe(false);
  });

  it.each([
    ["", "without a terminal frame"],
    ['data: {"type":"ok"', "without a terminal frame"],
    [item("x".repeat(100_000)), "exceeded maximum buffer size"],
  ])("rejects one overlapping read on truncation or overflow (%#)", async (tail, message) => {
    const client = testClient({
      maxSseBufferSize: 64,
      fetch: async () => sseResponse([encode(item("a") + item("b") + tail)]),
    });
    const stream = client.events.ping.iterate();
    const reads = [stream.next(), stream.next(), stream.next(), stream.next()];
    await expect(reads[0]).resolves.toEqual({ done: false, value: "a" });
    await expect(reads[1]).resolves.toEqual({ done: false, value: "b" });
    await expect(reads[2]).rejects.toThrow(message);
    await expect(reads[3]).resolves.toMatchObject({ done: true });
    expect((await stream.next()).done).toBe(true);
  });

  function push(start: (handlers: TransportSubscriptionOptions) => void, signal?: AbortSignal) {
    const unsubscribe = vi.fn();
    const client = createClient<TestProcedures>({
      transport: {
        ...httpTransport({ url: "/" }),
        subscription(_path, _input, opts) {
          start(opts!);
          return { unsubscribe };
        },
      },
    });
    return {
      iterator: client.events.ping.iterate(null, { signal }),
      unsubscribe,
    };
  }

  it.each([
    ["abort", false],
    ["return", false],
    ["abort", true],
    ["return", true],
  ] as const)("drops buffered data on %s (already terminal %s)", async (action, terminal) => {
    const controller = new AbortController();
    const { iterator, unsubscribe } = push((h) => {
      h.onData!("one");
      h.onData!("two");
      if (terminal) h.onError!(new RspcTransportError("failure"));
    }, controller.signal);
    expect((await iterator.next()).value).toBe("one");
    if (action === "abort") controller.abort();
    else await iterator.return();
    expect((await iterator.next()).done).toBe(true);
    expect(unsubscribe).toHaveBeenCalledOnce();
  });

  it("cancels a synchronous overflowing producer exactly once", async () => {
    const { iterator, unsubscribe } = push(({ onData }) => {
      for (let i = 0; i < 1026; i++) onData!(String(i));
    });
    expect((await iterator.next()).value).toBe("0");
    await expect(iterator.next()).rejects.toMatchObject({
      kind: "transport",
      reconnectable: false,
    });
    expect((await iterator.next()).done).toBe(true);
    expect(unsubscribe).toHaveBeenCalledOnce();
  });

  it("skips pre-aborted setup and reports a setup failure once", async () => {
    const start = vi.fn(() => {
      throw new Error("setup");
    });
    expect((await push(start, AbortSignal.abort()).iterator.next()).done).toBe(true);
    expect(start).not.toHaveBeenCalled();
    const { iterator } = push(start);
    await expect(iterator.next()).rejects.toThrow("setup");
    expect((await iterator.next()).done).toBe(true);
  });
});

describe("CLIENT-02 / CLIENT-03 / CLIENT-08 / CLIENT-09 / CLIENT-10: SSE subscriptions", () => {
  it("parses 1-byte-split UTF-8 SSE frames, ignores comments/event/id/retry, and cancels reader on done", async () => {
    let canceled = false;
    const wire = [
      ": keepalive\n\n",
      'event: custom\nid: 99\nretry: 5000\ndata: {"type":"ok","data":"hello 🚀 世界"}\n\n',
      'data: {"type":"ok","data":"second"}\n\n',
      'data: {"type":"done"}\n\n',
      'data: {"type":"ok","data":"TRAILING_MUST_BE_IGNORED"}\n\n',
    ].join("");

    const fetchMock = vi.fn<FetchLike>(async () =>
      sseResponse(splitOneByteAtATime(wire), {
        contentType: "text/event-stream; charset=utf-8",
        onCancel: () => {
          canceled = true;
        },
      }),
    );

    const client = testClient({ fetch: fetchMock });

    const received: string[] = [];
    let started = 0;
    let completed = 0;
    let errorSeen: unknown = null;

    await new Promise<void>((resolve) => {
      client.events.ping.subscribe(undefined, {
        onStarted: () => {
          started++;
        },
        onData: (val) => {
          received.push(val);
        },
        onError: (err) => {
          errorSeen = err;
          resolve();
        },
        onComplete: () => {
          completed++;
          resolve();
        },
      });
    });

    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(started).toBe(1);
    expect(completed).toBe(1);
    expect(errorSeen).toBeNull();
    expect(received).toEqual(["hello 🚀 世界", "second"]);
    expect(canceled).toBe(true);
  });

  it("stops immediately when unsubscribe() is called synchronously inside onData with multiple frames in one chunk (CLIENT-08)", async () => {
    let canceled = false;
    const singleChunk = new TextEncoder().encode(
      'data: {"type":"ok","data":"first"}\n\n' +
        'data: {"type":"ok","data":"second"}\n\n' +
        'data: {"type":"done"}\n\n',
    );

    const client = testClient({
      fetch: async () =>
        sseResponse([singleChunk], {
          onCancel: () => {
            canceled = true;
          },
        }),
    });

    const received: string[] = [];
    let completed = false;
    let errored = false;

    await new Promise<void>((resolve) => {
      const sub = client.events.ping.subscribe(undefined, {
        onData(val) {
          received.push(val);
          sub.unsubscribe();
          queueMicrotask(resolve);
        },
        onComplete() {
          completed = true;
        },
        onError() {
          errored = true;
        },
      });
    });

    expect(received).toEqual(["first"]);
    expect(completed).toBe(false);
    expect(errored).toBe(false);
    expect(canceled).toBe(true);
  });

  it("reports SSE truncation (EOF without terminal frame) as RspcTransportError and never reconnects (SSE-08, CLIENT-10)", async () => {
    const fetchMock = vi.fn<FetchLike>(async () =>
      sseResponse([new TextEncoder().encode('data: {"type":"ok","data":"partial"}\n\n')]),
    );

    const client = testClient({ fetch: fetchMock });

    const received: string[] = [];
    const err = await new Promise<unknown>((resolve) => {
      client.events.ping.subscribe(undefined, {
        onData: (v) => received.push(v),
        onError: (e) => resolve(e),
        onComplete: () => resolve("unexpected-complete"),
      });
    });

    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(received).toEqual(["partial"]);
    expect(err).toBeInstanceOf(RspcTransportError);
    if (isRspcError(err) && err.kind === "transport") {
      expect(err.reconnectable).toBe(true);
      expect(err.status).toBe(200);
    }
  });

  it("handles pre-stream non-SSE error/failure/HTML responses on subscriptions (CLIENT-03 / RES-03)", async () => {
    const cases: Array<{
      res: () => Response;
      kind: "framework" | "transport";
    }> = [
      {
        res: () => jsonResponse({ type: "failure", code: "BadInput", message: "bad" }, 400),
        kind: "framework",
      },
      {
        res: () => new Response("<html>503</html>", { status: 503 }),
        kind: "transport",
      },
      {
        res: () => jsonResponse({ type: "ok", data: "wrong-ct" }, 200),
        kind: "transport",
      },
    ];

    for (const c of cases) {
      const client = testClient({ fetch: async () => c.res() });
      let started = false;
      const err = await new Promise<unknown>((resolve) => {
        client.events.ticks.subscribe(1, {
          onStarted: () => {
            started = true;
          },
          onError: (e) => resolve(e),
        });
      });
      expect(started).toBe(false);
      expect(isRspcError(err) && err.kind === c.kind).toBe(true);
    }
  });
});

describe("CLIENT-07: AbortSignal semantics", () => {
  it("rethrows the exact abort reason on unary calls without wrapping in RspcError", async () => {
    const ac = new AbortController();
    const customReason = { tag: "MY_CUSTOM_ABORT" };

    const mockFetch: FetchLike = async (_url, init) => {
      expect(init?.signal).toBe(ac.signal);
      ac.abort(customReason);
      throw init?.signal?.reason;
    };

    const client = testClient({ fetch: mockFetch });

    try {
      await client.version.query(undefined, { signal: ac.signal });
      expect.unreachable("should have rejected");
    } catch (err) {
      expect(err).toBe(customReason);
      expect(isRspcError(err)).toBe(false);
    }
  });

  it("delivers nothing and does not call fetch when subscription signal is already aborted", () => {
    const ac = new AbortController();
    ac.abort();
    const fetchMock = vi.fn<FetchLike>();

    const client = testClient({ fetch: fetchMock });

    const onStarted = vi.fn();
    const onData = vi.fn();
    const onError = vi.fn();
    const onComplete = vi.fn();

    client.events.ping.subscribe(undefined, {
      signal: ac.signal,
      onStarted,
      onData,
      onError,
      onComplete,
    });

    expect(fetchMock).not.toHaveBeenCalled();
    expect(onStarted).not.toHaveBeenCalled();
    expect(onData).not.toHaveBeenCalled();
    expect(onError).not.toHaveBeenCalled();
    expect(onComplete).not.toHaveBeenCalled();
  });

  it("cancels reader and delivers nothing further when subscription signal aborts mid-stream", async () => {
    const ac = new AbortController();
    let canceled = false;
    let releaseSecond: (() => void) | undefined;

    const client = testClient({
      fetch: async () =>
        sseResponse(
          [
            new TextEncoder().encode('data: {"type":"ok","data":"one"}\n\n'),
            new TextEncoder().encode('data: {"type":"ok","data":"two"}\n\n'),
          ],
          {
            onPull: async (idx) => {
              if (idx === 1) {
                await new Promise<void>((r) => {
                  releaseSecond = r;
                });
              }
            },
            onCancel: () => {
              canceled = true;
              releaseSecond?.();
            },
          },
        ),
    });

    const received: string[] = [];
    const onError = vi.fn();
    const onComplete = vi.fn();

    await new Promise<void>((resolve) => {
      client.events.ping.subscribe(undefined, {
        signal: ac.signal,
        onData(val) {
          received.push(val);
          ac.abort();
          setTimeout(resolve, 20);
        },
        onError,
        onComplete,
      });
    });

    expect(received).toEqual(["one"]);
    expect(canceled).toBe(true);
    expect(onError).not.toHaveBeenCalled();
    expect(onComplete).not.toHaveBeenCalled();
  });
});

describe("CLIENT-11 & Proxy hygiene", () => {
  it("looks up globalThis.fetch dynamically on each call", async () => {
    const origFetch = globalThis.fetch;
    try {
      const client = createClient<TestProcedures>({
        transport: httpTransport({
          url: "http://example.test/rspc",
          subscriptions: subscriptions(),
        }),
      });

      globalThis.fetch = async () => jsonResponse({ type: "ok", data: "v1" });
      expect(await client.version.query()).toBe("v1");

      globalThis.fetch = async () => jsonResponse({ type: "ok", data: "v2" });
      expect(await client.version.query()).toBe("v2");
    } finally {
      globalThis.fetch = origFetch;
    }
  });

  it("keeps proxy paths immutable across detached method reuse and does not trap Promise.resolve", async () => {
    const seen: string[] = [];
    const client = testClient({
      fetch: async (url) => {
        seen.push(url);
        return jsonResponse({ type: "ok", data: "ok" });
      },
    });

    // Must not hang when returned from an async function (`client.then` is undefined).
    const awaitedClient = await Promise.resolve(client);
    expect(awaitedClient).toBe(client);

    // Reusing a detached procedure method must not mutate its path array.
    const getVersion = client.version.query;
    await getVersion();
    await getVersion();
    expect(seen).toEqual(["/rspc/version", "/rspc/version"]);
  });
});

describe("Audit regressions: B2, I1–I8, and edge cases", () => {
  it("B2: unary call rejects immediately on text/event-stream and cancels body", async () => {
    let canceled = false;
    const client = testClient({
      fetch: async () =>
        sseResponse([new TextEncoder().encode(": keepalive\n\n")], {
          onCancel: () => {
            canceled = true;
          },
        }),
    });

    try {
      await client.version.query();
      expect.unreachable("should reject");
    } catch (err) {
      // I1: `instanceof RspcError` narrows directly to the union!
      if (err instanceof RspcError && err.kind === "transport") {
        expect(err.status).toBe(200);
      } else {
        expect.unreachable("expected RspcTransportError");
      }
    }
    expect(canceled).toBe(true);
  });

  it("I1 & I5: instanceof RspcError narrows union, works via global brand symbol, and omits cause when unset", () => {
    const errNoCause = new RspcTransportError("no cause", { status: 502 });
    expect("cause" in errNoCause).toBe(false);
    expect(Object.keys(errNoCause)).not.toContain("name");

    const errWithCause = new RspcTransportError("with cause", {
      cause: new Error("boom"),
    });
    expect("cause" in errWithCause).toBe(true);

    // Simulate an error created in another module realm (ESM vs CJS) with the same brand symbol.
    const foreignError = Object.assign(new Error("from cjs"), {
      [Symbol.for("rspc.error")]: true,
      kind: "framework",
      code: "NotFound",
      status: 404,
    });
    expect(isRspcError(foreignError)).toBe(true);
    expect(foreignError instanceof RspcError).toBe(true);
    expect(foreignError instanceof RspcFrameworkError).toBe(true);
    expect(foreignError instanceof RspcDomainError).toBe(false);
    expect(foreignError instanceof RspcTransportError).toBe(false);

    const unknownErr: unknown = new RspcFrameworkError("BadInput", "bad", 400);
    if (unknownErr instanceof RspcError) {
      if (unknownErr.kind === "framework") {
        expect(unknownErr.code).toBe("BadInput");
        expect(unknownErr.status).toBe(400);
      } else {
        expect.unreachable("expected framework");
      }
    }
  });

  it("I2: procedures with input: any accept arbitrary values", async () => {
    type AnyProcs = {
      dynamic: {
        kind: "query";
        input: any;
        output: string;
        error: null;
      };
      dynSub: {
        kind: "subscription";
        input: any;
        output: string;
        error: null;
      };
    };

    const urls: string[] = [];
    const client = createClient<AnyProcs>({
      transport: httpTransport({
        url: "/rspc",
        subscriptions: subscriptions(),
        fetch: async (url) => {
          urls.push(url);
          return jsonResponse({ type: "ok", data: "ok" });
        },
      }),
    });

    await client.dynamic.query({ hello: 123 });
    await client.dynamic.query();
    expect(urls[0]).toContain("input=");
    expect(urls[1]).toBe("/rspc/dynamic");
  });

  it("I3: throwing subscription callback stops stream, aborts fetch, and reports via reportError without unhandledRejection", async () => {
    const reported: unknown[] = [];
    const origReportError = (globalThis as { reportError?: unknown }).reportError;
    (globalThis as { reportError?: (e: unknown) => void }).reportError = (e) => {
      reported.push(e);
    };

    let canceled = false;
    let fetchSignalAborted = false;

    try {
      const client = testClient({
        fetch: async (_url, init) => {
          init?.signal?.addEventListener("abort", () => {
            fetchSignalAborted = true;
          });
          return sseResponse(
            [
              new TextEncoder().encode(
                'data: {"type":"ok","data":"first"}\n\ndata: {"type":"ok","data":"second"}\n\n',
              ),
            ],
            {
              onCancel: () => {
                canceled = true;
              },
            },
          );
        },
      });

      const boom = new Error("user callback exploded");
      const onError = vi.fn();
      const received: string[] = [];

      client.events.ping.subscribe(undefined, {
        onData(val) {
          received.push(val);
          throw boom;
        },
        onError,
      });

      await new Promise((r) => setTimeout(r, 30));

      expect(received).toEqual(["first"]);
      expect(reported).toEqual([boom]);
      expect(onError).not.toHaveBeenCalled();
      expect(canceled).toBe(true);
      expect(fetchSignalAborted).toBe(true);
    } finally {
      (globalThis as { reportError?: unknown }).reportError = origReportError;
    }
  });

  it("I4: onError fires asynchronously after subscribe() returns even for BigInt input", async () => {
    const client = testClient({
      fetch: async () => jsonResponse({ type: "ok", data: "unused" }),
    });

    const err = await new Promise<unknown>((resolve) => {
      // Accessing `sub` inside `onError` would throw TDZ ReferenceError if synchronous!
      const sub = (client.events.ticks.subscribe as any)(123n, {
        onError(e: unknown) {
          sub.unsubscribe();
          resolve(e);
        },
      });
    });

    expect(err instanceof RspcError && err.kind === "transport").toBe(true);
  });

  it("I7 & I8: detached .call/.apply/.bind work, clients do not share proxy targets, and coercion/constructor calls are safe", async () => {
    const urls: string[] = [];
    const transport = httpTransport({
      url: "/rspc",
      subscriptions: subscriptions(),
      fetch: async (url) => {
        urls.push(url);
        return jsonResponse({ type: "ok", data: "ok" });
      },
    });
    const clientA = createClient<TestProcedures>({ transport });
    const clientB = createClient<TestProcedures>({ transport });

    // I8: freezing clientA must not affect clientB.
    Object.freeze(clientA);
    expect(await clientB.version.query()).toBe("ok");

    // I7: .call / .apply / .bind on detached procedure methods.
    const fn = clientB.users.get.query;
    // oxlint-disable-next-line eslint/no-useless-call -- explicitly testing Proxy .call trap
    await fn.call(null, { id: 1 });
    // oxlint-disable-next-line eslint/no-useless-call -- explicitly testing Proxy .apply trap
    await fn.apply(null, [{ id: 2 }]);
    const bound = fn.bind(null, { id: 3 });
    await bound();

    expect(urls).toEqual([
      "/rspc/version",
      `/rspc/users.get?input=${encodeURIComponent('{"id":1}')}`,
      `/rspc/users.get?input=${encodeURIComponent('{"id":2}')}`,
      `/rspc/users.get?input=${encodeURIComponent('{"id":3}')}`,
    ]);

    // Coercion & Object.prototype guardrails
    // oxlint-disable-next-line typescript/no-base-to-string -- explicitly testing Proxy toString trap
    expect(String(clientB)).toContain("rspcClient");
    expect(JSON.stringify({ client: clientB })).toBe("{}");
    expect(() => (clientB.users as any).constructor()).toThrow(/Invalid rspc client call/);
  });

  it("strips Content-Type on GET and handles already-aborted unary calls before BigInt/headers", async () => {
    let seenGetCt: string | null = "not-checked";
    const client = testClient({
      headers: { "Content-Type": "application/json", "X-Custom": "1" },
      fetch: async (_url, init) => {
        const h = new Headers(init?.headers);
        seenGetCt = h.get("content-type");
        return jsonResponse({ type: "ok", data: "ok" });
      },
    });
    await client.version.query();
    expect(seenGetCt).toBeNull();

    // Already-aborted unary call rejects with abort reason even with BigInt input
    const ac = new AbortController();
    const reason = new Error("pre-aborted");
    ac.abort(reason);
    const headersSpy = vi.fn(() => ({}));
    const abortClient = testClient({
      headers: headersSpy,
      fetch: async () => jsonResponse({ type: "ok", data: "ok" }),
    });
    await expect(
      (abortClient.users.create.mutate as any)(123n, { signal: ac.signal }),
    ).rejects.toBe(reason);
    expect(headersSpy).not.toHaveBeenCalled();
  });

  it.each([
    ["in a chunk", [0xff, 0xfe, 0x0a, 0x0a]],
    ["at EOF", [0xe2, 0x82]],
  ] as const)("rejects invalid SSE UTF-8 %s", async (_, bytes) => {
    const client = testClient({
      fetch: async () => sseResponse([new Uint8Array(bytes)]),
    });
    const err = await new Promise<unknown>((resolve) => {
      client.events.ping.subscribe(undefined, { onError: resolve });
    });
    expect(err).toBeInstanceOf(RspcTransportError);
    expect(err).toMatchObject({
      kind: "transport",
      message: expect.stringContaining("invalid UTF-8"),
    });
  });
});

describe("Base URL query/fragment handling and headers abort races", () => {
  it("preserves base query strings, drops fragments, and keeps relative URLs (CLIENT-01)", async () => {
    const urls: string[] = [];
    const mockFetch: FetchLike = async (input) => {
      urls.push(input);
      return jsonResponse({ type: "ok", data: "ok" });
    };
    const clientFor = (url: string) =>
      createClient<TestProcedures>({
        transport: httpTransport({ url, fetch: mockFetch, subscriptions: subscriptions() }),
      });

    await clientFor("https://api/rspc?token=abc").users.get.query({ id: 1 });
    await clientFor("https://api/rspc?token=abc").users.get.query({ id: 1 }, { method: "POST" });
    await clientFor("https://api/rspc#frag").version.query();
    await clientFor("https://api/rspc/?a=1").version.query();
    await clientFor("/rspc?x=1").version.query();

    expect(urls).toEqual([
      `https://api/rspc/users.get?token=abc&input=${encodeURIComponent('{"id":1}')}`,
      "https://api/rspc/users.get?token=abc",
      "https://api/rspc/version",
      "https://api/rspc/version?a=1",
      "/rspc/version?x=1",
    ]);
  });

  it("rejects with the exact abort reason when headers() rejects after the signal aborts (CLIENT-07)", async () => {
    const ac = new AbortController();
    const reason = { tag: "ABORTED_DURING_HEADERS" };
    const headersError = new Error("headers failed");

    const client = testClient({
      headers: async () => {
        ac.abort(reason);
        throw headersError;
      },
      fetch: async () => jsonResponse({ type: "ok", data: "ok" }),
    });

    await expect(client.version.query(undefined, { signal: ac.signal })).rejects.toBe(reason);
  });

  it("rejects promptly with the abort reason when headers() never settles (CLIENT-07)", async () => {
    const ac = new AbortController();
    const reason = new Error("aborted while headers pending");
    let markStarted: () => void = () => {};
    const started = new Promise<void>((resolve) => {
      markStarted = resolve;
    });

    const client = testClient({
      headers: () => {
        markStarted();
        return new Promise(() => {});
      },
      fetch: async () => jsonResponse({ type: "ok", data: "ok" }),
    });

    const promise = client.version.query(undefined, { signal: ac.signal });
    await started;
    ac.abort(reason);

    const outcome = await Promise.race([
      promise.then(
        () => "resolved" as const,
        (err: unknown) => err,
      ),
      new Promise<"timed-out">((resolve) => {
        setTimeout(() => resolve("timed-out"), 100);
      }),
    ]);

    expect(outcome).toBe(reason);
  });

  it("logs callback errors with console.error when reportError is unavailable (CLIENT-11)", async () => {
    const holder = globalThis as { reportError?: unknown };
    const original = holder.reportError;
    delete holder.reportError;

    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});

    try {
      const boom = new Error("onData exploded");
      let canceled = false;

      const client = testClient({
        fetch: async () =>
          sseResponse([new TextEncoder().encode('data: {"type":"ok","data":"one"}\n\n')], {
            onCancel: () => {
              canceled = true;
            },
          }),
      });

      client.events.ping.subscribe(undefined, {
        onData: () => {
          throw boom;
        },
      });

      await new Promise((resolve) => setTimeout(resolve, 30));

      expect(consoleError.mock.calls.some((call) => call.includes(boom))).toBe(true);
      expect(canceled).toBe(true);
    } finally {
      consoleError.mockRestore();
      if (original === undefined) {
        delete holder.reportError;
      } else {
        holder.reportError = original;
      }
    }
  });
});

type AuthMwError = { code: "Expired" } | { code: "Forbidden" };

type AuthProcedure<Kind, Input = null, Output = string> = {
  kind: Kind;
  input: Input;
  output: Output;
  error: AppError;
  context: { auth: ContextHeaderValue<"auth"> };
  middlewareError: AuthMwError;
};

type ContextProcedures = {
  publicPing: {
    kind: "query";
    input: null;
    output: string;
    error: never;
  };
  profile: {
    kind: "query";
    input: null;
    output: string;
    error: AppError;
    context: {
      auth: ContextHeaderValue<"auth">;
      tenant: ContextHeaderValue<"tenant"> | null;
    };
    middlewareError: AuthMwError;
  };
  update: AuthProcedure<"mutation", { name: string }>;
  feed: AuthProcedure<"subscription">;
};

const ctxHeaders = {
  auth: "authorization",
  tenant: "x-tenant-id",
} as const;

function contextClient(
  options: Omit<HttpTransportOptions, "url" | "subscriptions"> & {
    subscriptionMethod?: "GET" | "POST";
  },
) {
  const { subscriptionMethod, ...rest } = options;
  return createClient<ContextProcedures>({
    contextHeaders: ctxHeaders,
    transport: httpTransport({
      url: "/rspc",
      ...rest,
      subscriptions: subscriptions({ method: subscriptionMethod }),
    }),
  });
}

/** Asserts a call fails locally with `ContextHeader` (status 0) and returns the error. */
async function rejectsContextHeader(call: Promise<unknown>): Promise<RspcFrameworkError> {
  const err = await call.then(
    () => expect.unreachable("expected a local ContextHeader error"),
    (error: unknown) => error,
  );
  expect(err).toBeInstanceOf(RspcFrameworkError);
  expect(err).toMatchObject({ code: "ContextHeader", status: 0 });
  return err as RspcFrameworkError;
}

describe("ContextHeader & RspcMiddlewareError (CTX-06, CTX-07, ENV-01)", () => {
  it("resolves static shorthand and dynamic value({ signal }) concurrently and strips contextHeaders from static/call headers", async () => {
    const seenHeaders: Headers[] = [];
    const seenSignals: (AbortSignal | undefined)[] = [];

    // Barrier proving headers() and both context value() callbacks start concurrently (Promise.all).
    let started = 0;
    let releaseBarrier: () => void = () => {};
    const barrier = new Promise<void>((resolve) => {
      releaseBarrier = resolve;
    });
    const bump = async () => {
      started += 1;
      if (started === 3) releaseBarrier();
      await barrier;
    };

    const client = contextClient({
      headers: async () => {
        await bump();
        return {
          Authorization: "Bearer STALE_STATIC_MUST_BE_STRIPPED",
          "X-Tenant-Id": "STALE_TENANT_MUST_BE_STRIPPED",
          "X-Custom": "keep-me",
        };
      },
      fetch: async (_url, init) => {
        seenHeaders.push(new Headers(init?.headers));
        return jsonResponse({ type: "ok", data: "ok" });
      },
    });

    const ac = new AbortController();
    const auth = contextHeader("auth", {
      id: "user_1",
      value: async ({ signal }) => {
        seenSignals.push(signal);
        await bump();
        return "Bearer fresh-token";
      },
    });
    const tenant = contextHeader("tenant", {
      id: "org_1",
      value: async ({ signal }) => {
        seenSignals.push(signal);
        await bump();
        return "org_1";
      },
    });

    await client.profile.query(null, {
      signal: ac.signal,
      headers: {
        authorization: "Bearer CALL_HEADER_MUST_BE_STRIPPED",
        "x-other": "yes",
      },
      context: { auth, tenant },
    });

    expect(seenSignals).toEqual([ac.signal, ac.signal]);
    expect(seenHeaders[0]?.get("authorization")).toBe("Bearer fresh-token");
    expect(seenHeaders[0]?.get("x-tenant-id")).toBe("org_1");
    expect(seenHeaders[0]?.get("x-custom")).toBe("keep-me");
    expect(seenHeaders[0]?.get("x-other")).toBe("yes");

    // Static shorthand + optional null: stripped even when tenant is null or procedure has no context!
    const simpleClient = contextClient({
      headers: {
        Authorization: "Bearer SMUGGLED",
        "X-Tenant-Id": "SMUGGLED_TENANT",
      },
      fetch: async (_url, init) => {
        seenHeaders.push(new Headers(init?.headers));
        return jsonResponse({ type: "ok", data: "ok" });
      },
    });

    await simpleClient.publicPing.query();
    expect(seenHeaders[1]?.get("authorization")).toBeNull();
    expect(seenHeaders[1]?.get("x-tenant-id")).toBeNull();

    await simpleClient.profile.query(null, {
      context: {
        auth: contextHeader("auth", "Bearer static-shorthand"),
        tenant: null,
      },
    });
    expect(seenHeaders[2]?.get("authorization")).toBe("Bearer static-shorthand");
    expect(seenHeaders[2]?.get("x-tenant-id")).toBeNull();
  });

  it("rethrows value() errors unchanged and rejects empty/non-string values locally with ContextHeader (CTX-07)", async () => {
    expect(() => contextHeader("auth", { id: "", value: () => "Bearer x" })).toThrow(TypeError);
    expect(() => contextHeader("tenant", "")).toThrow(TypeError);

    const fetchSpy = vi.fn(async () => jsonResponse({ type: "ok", data: "never" }));
    const client = contextClient({ fetch: fetchSpy });

    class SessionExpiredError extends Error {}
    const sessionErr = new SessionExpiredError("re-login required");
    const failingAuth = contextHeader("auth", {
      id: "user_1",
      value: async () => {
        throw sessionErr;
      },
    });

    await expect(
      client.profile.query(null, {
        context: { auth: failingAuth, tenant: null },
      }),
    ).rejects.toBe(sessionErr);
    expect(fetchSpy).not.toHaveBeenCalled();

    const emptyAuth = contextHeader("auth", {
      id: "user_1",
      value: async () => "",
    });
    try {
      await client.profile.query(null, {
        context: { auth: emptyAuth, tenant: null },
      });
      expect.unreachable("empty context value must reject");
    } catch (err) {
      expect(err).toBeInstanceOf(RspcFrameworkError);
      if (err instanceof RspcFrameworkError) {
        expect(err.code).toBe("ContextHeader");
        expect(err.status).toBe(0);
      }
    }
    expect(fetchSpy).not.toHaveBeenCalled();

    // Invalid non-string (e.g. number) MUST still reject locally without echoing the value.
    // @ts-expect-error number is not a valid ContextHeaderConfig.value return
    const invalidAuth = contextHeader("auth", { id: "user_1", value: async () => 12345 });
    const invalid = await rejectsContextHeader(
      client.profile.query(null, { context: { auth: invalidAuth, tenant: null } }),
    );
    expect(invalid.message).not.toContain("12345");
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("omits null/undefined contextHeader values on optional headers and rejects locally on required headers (CTX-07)", async () => {
    const seenHeaders: Headers[] = [];
    const lastHeader = (name: string) => seenHeaders.at(-1)?.get(name);
    const fetchSpy = vi.fn<FetchLike>(async (url, init) => {
      seenHeaders.push(new Headers(init?.headers));
      if (!/Feed|\/feed/.test(url)) return jsonResponse({ type: "ok", data: "ok" });
      const events = 'data: {"type":"ok","data":"tick"}\n\ndata: {"type":"done"}\n\n';
      return sseResponse([new TextEncoder().encode(events)]);
    });

    type OptionalAuth<Kind> = {
      kind: Kind;
      input: null;
      output: string;
      error: AppError;
      context: { auth: ContextHeaderValue<"auth"> | null };
    };
    const client = createClient<
      ContextProcedures & {
        optionalFeed: OptionalAuth<"subscription">;
        optionalMut: OptionalAuth<"mutation">;
      }
    >({
      contextHeaders: ctxHeaders,
      procedureContext: [
        [
          ["profile"],
          [
            ["auth", true],
            ["tenant", false],
          ],
        ],
        [["update"], [["auth", true]]],
        [["feed"], [["auth", true]]],
        [["optionalFeed"], [["auth", false]]],
        [["optionalMut"], [["auth", false]]],
      ],
      transport: httpTransport({
        url: "/rspc",
        headers: { Authorization: "Bearer SMUGGLED", "X-Tenant-Id": "SMUGGLED_TENANT" },
        fetch: fetchSpy,
        subscriptions: subscriptions(),
      }),
    });
    const bearer = contextHeader("auth", "Bearer tok");

    // Optional header returning null or undefined omits the header cleanly (and strips any static header).
    for (const missing of [null, undefined]) {
      const tenant = contextHeader("tenant", { id: "org_none", value: async () => missing });
      await expect(client.profile.query(null, { context: { auth: bearer, tenant } })).resolves.toBe(
        "ok",
      );
      expect(lastHeader("authorization")).toBe("Bearer tok");
      expect(lastHeader("x-tenant-id")).toBeNull();
    }

    // Optional auth header returning null omits it on mutation .outcome() and on subscriptions.
    const signedOut = {
      auth: contextHeader("auth", { id: "signed-out", value: async () => null }),
    };
    expect(await client.optionalMut.outcome(null, { context: signedOut })).toEqual({
      write: "acknowledged",
      result: { data: "ok", refreshed: [] },
    });
    expect(lastHeader("authorization")).toBeNull();
    const subItems: string[] = [];
    await new Promise<void>((resolve, reject) => {
      client.optionalFeed.subscribe(null, {
        context: signedOut,
        onData: (v) => subItems.push(v),
        onComplete: resolve,
        onError: reject,
      });
    });
    expect(subItems).toEqual(["tick"]);
    expect(lastHeader("authorization")).toBeNull();

    const callsBeforeErrors = fetchSpy.mock.calls.length;
    // Required header returning null or undefined fails locally before dispatch on query,
    // mutation .outcome() (a pre-dispatch provider rejection) and subscription.
    for (const missing of [null, undefined]) {
      const auth = contextHeader("auth", { id: "user_1", value: async () => missing });
      await rejectsContextHeader(client.profile.query(null, { context: { auth, tenant: null } }));
      const outcome = await client.update.outcome({ name: "x" }, { context: { auth } });
      expect(outcome).toMatchObject({ write: "rejected", failure: { kind: "provider" } });
      expect(outcome.write === "rejected" && outcome.failure.cause).toBeInstanceOf(
        RspcFrameworkError,
      );
      await rejectsContextHeader(
        new Promise((_, reject) => {
          client.feed.subscribe(null, { context: { auth }, onError: reject });
        }),
      );
    }

    // Empty string "" on an OPTIONAL header MUST still fail locally (no silent empty headers).
    const emptyTenant = contextHeader("tenant", { id: "org_1", value: async () => "" });
    await rejectsContextHeader(
      client.profile.query(null, { context: { auth: bearer, tenant: emptyTenant } }),
    );
    expect(fetchSpy).toHaveBeenCalledTimes(callsBeforeErrors);

    // Without procedureContext metadata (unknown requirement), null/undefined omits the header cleanly.
    const noMetaClient = contextClient({ fetch: fetchSpy });
    const context = {
      auth: contextHeader("auth", { id: "anon", value: () => null }),
      tenant: contextHeader("tenant", { id: "none", value: () => undefined }),
    };
    await expect(noMetaClient.profile.query(null, { context })).resolves.toBe("ok");
    expect(lastHeader("authorization")).toBeNull();
    expect(lastHeader("x-tenant-id")).toBeNull();
  });

  it("parses middleware_error into RspcMiddlewareError on unary and SSE calls", async () => {
    const unaryClient = contextClient({
      fetch: async () =>
        jsonResponse({ type: "middleware_error", error: { code: "Forbidden" } }, 403),
    });

    try {
      await unaryClient.profile.query(null, {
        context: {
          auth: contextHeader("auth", "Bearer tok"),
          tenant: null,
        },
      });
      expect.unreachable("should throw RspcMiddlewareError");
    } catch (err) {
      expect(err).toBeInstanceOf(RspcError);
      expect(err).toBeInstanceOf(RspcMiddlewareError);
      expect(isRspcError(err)).toBe(true);
      if (isRspcError<AppError, AuthMwError>(err) && err.kind === "middleware") {
        expect(err.status).toBe(403);
        expect(err.error).toEqual({ code: "Forbidden" });
      } else {
        expect.unreachable("expected middleware error");
      }
    }

    // SSE terminal middleware_error
    const sseClient = contextClient({
      fetch: async () =>
        sseResponse([
          new TextEncoder().encode(
            'data: {"type":"middleware_error","error":{"code":"Expired"}}\n\n',
          ),
        ]),
    });

    const sseErr = await new Promise<unknown>((resolve) => {
      sseClient.feed.subscribe(null, {
        context: { auth: contextHeader("auth", "Bearer expired") },
        onError: (e) => resolve(e),
      });
    });
    expect(sseErr).toBeInstanceOf(RspcMiddlewareError);
    if (isRspcError<AppError, AuthMwError>(sseErr) && sseErr.kind === "middleware") {
      expect(sseErr.error).toEqual({ code: "Expired" });
      expect(sseErr.status).toBe(200);
    } else {
      expect.unreachable("expected middleware error from SSE");
    }
  });

  it("enforces compile-time ContextHeader safety", () => {
    const transport = httpTransport({
      url: "/rspc",
      subscriptions: subscriptions(),
      fetch: async () => jsonResponse({ type: "ok", data: "ok" }),
    });

    function typeChecks() {
      // @ts-expect-error contextHeaders is required when router declares context header
      createClient<ContextProcedures>({ transport });

      const client = createClient<ContextProcedures>({
        transport,
        contextHeaders: ctxHeaders,
      });

      const auth = contextHeader("auth", "Bearer ok");
      const tenant = contextHeader("tenant", "org_1");

      // @ts-expect-error missing context on context-requiring procedure
      void client.profile.query(null);
      void client.profile.query(null, {
        // @ts-expect-error raw string rejected instead of ContextHeaderValue
        context: { auth: "Bearer raw", tenant },
      });
      void client.profile.query(null, {
        // @ts-expect-error wrong key brand rejected
        context: { auth: tenant, tenant: null },
      });
      // @ts-expect-error null rejected for required context key
      void client.profile.query(null, { context: { auth: null, tenant: null } });
      // @ts-expect-error context rejected on procedure without context header
      void client.publicPing.query(null, { context: { auth } });

      // @ts-expect-error iteration requires the same context as subscription
      client.feed.iterate();
      // @ts-expect-error only subscriptions are iterable
      client.publicPing.iterate();
      // @ts-expect-error wrong input
      client.feed.iterate(1, { context: { auth } });

      // Valid calls compile cleanly
      void client.profile.query(null, { context: { auth, tenant: null } });
      void client.update.mutate({ name: "Ada" }, { context: { auth } });
      void client.feed.subscribe(null, {
        context: { auth },
        onError: (err) => {
          if (err.kind === "middleware") {
            expectTypeOf(err.error.code).toEqualTypeOf<"Expired" | "Forbidden">();
          }
        },
      });
    }

    expect(typeof typeChecks).toBe("function");
  });
});

it("reports callback errors without throwing even when error reporting itself throws", () => {
  const report = vi.fn();
  vi.stubGlobal("reportError", report);
  try {
    reportCallbackError(new Error("boom"));
    expect(report).toHaveBeenCalledOnce();
  } finally {
    vi.unstubAllGlobals();
  }

  const fail = () => {
    throw new Error("reporting failed");
  };
  const log = vi.spyOn(console, "error").mockImplementation(fail);
  try {
    for (const reporter of [fail, undefined]) {
      vi.stubGlobal("reportError", reporter);
      expect(() => reportCallbackError(new Error("boom"))).not.toThrow();
    }
    expect(log).toHaveBeenCalled();
  } finally {
    log.mockRestore();
    vi.unstubAllGlobals();
  }
});

describe("single-flight mutations", () => {
  const input = { name: "Ada" };
  function budgetClient(envelope: unknown, index: number) {
    const bodies: unknown[] = [];
    const client = testClient({
      maxRequestBytes: new TextEncoder().encode(JSON.stringify(envelope)).length,
      fetch: async (_, init) => {
        bodies.push(JSON.parse(String(init?.body)));
        return jsonResponse({
          type: "ok",
          data: { id: 1, name: "Ada" },
          change: { tags: ["Version"] },
          refreshed: [{ index, data: "v2", fresh: { etag: "v2", tags: ["Version"] } }],
        });
      },
    });
    return { bodies, client };
  }

  it("budgets maxReads with the offers and preserves positions after matching", async () => {
    const refresh = [
      { path: ["search"], input: "💡" },
      { path: ["version"], input: null },
    ];
    const { bodies, client } = budgetClient({ input, refresh, maxReads: 1 }, 1);
    const queries = [client.search.at("💡"), client.version.at(null)] as const;
    const execute = (maxReads: number) =>
      client.users.create.execute(input, { refresh: queries, maxReads });
    expect((await execute(1)).refreshed).toStrictEqual([undefined, "v2"]);
    expect((await execute(0)).refreshed).toStrictEqual([undefined, undefined]);
    expect((await execute(10)).refreshed).toStrictEqual([undefined, undefined]);
    for (const invalid of [-1, 0.1, NaN, Infinity]) {
      await expect(execute(invalid)).rejects.toThrow(/maxReads/);
    }
    expect(bodies).toEqual([
      { input, refresh, maxReads: 1 },
      { input },
      { input, refresh: refresh.slice(0, 1), maxReads: 10 },
    ]);
  });

  it("caps distinct offers locally, budgets the deadline and retains duplicate slots", async () => {
    const query = { path: ["version"], input: null };
    const { bodies, client } = budgetClient({ input, refresh: [query], timeoutMs: 99 }, 0);
    const version = client.version.at(null);
    const refresh = [version, client.search.at("private"), version] as const;
    const execute = (maxCandidates: number, timeoutMs: number) =>
      client.users.create.execute(input, { refresh, maxCandidates, timeoutMs });
    expect((await execute(1, 99)).refreshed).toStrictEqual(["v2", undefined, "v2"]);
    for (const [count, timeout] of [
      [0, 99],
      [1, 0],
      [1, 100],
    ] as const) {
      expect((await execute(count, timeout)).refreshed).toStrictEqual([
        undefined,
        undefined,
        undefined,
      ]);
    }
    await expect(execute(1, -1)).rejects.toThrow(/timeoutMs/);
    await expect(execute(0.1, 10)).rejects.toThrow(/maxCandidates/);
    expect(bodies).toEqual([
      { input, refresh: [query], timeoutMs: 99 },
      { input },
      { input },
      { input },
    ]);
  });

  it("preserves tuple positions, skips oversized inputs and coalesces identical requests", async () => {
    const client = testClient({
      fetch: async (_, init) => {
        expect(JSON.parse(String(init?.body))).toEqual({
          input,
          refresh: [
            { path: ["version"], input: null },
            { path: ["users", "get"], input: { id: 1 } },
          ],
        });
        return jsonResponse({
          type: "ok",
          data: { id: 1, name: "Ada" },
          change: { tags: ["Users/1", "Version"] },
          refreshed: [
            { index: 1, data: null, fresh: { etag: "u1", tags: ["Users/1"] } },
            { index: 0, data: "v2", fresh: { etag: "v2", tags: ["Version"] } },
          ],
        });
      },
    });
    const query = client.users.get.at({ id: 1 });
    const result = await client.users.create.execute(input, {
      refresh: [client.search.at("💡".repeat(3000)), client.version.at(null), query, query],
    });
    expectTypeOf(result.refreshed[1]).toEqualTypeOf<string | undefined>();
    expectTypeOf(result.refreshed[2]).toEqualTypeOf<
      { id: number; name: string } | null | undefined
    >();
    expect(result.refreshed).toStrictEqual([undefined, "v2", null, null]);
    expect(result.data).toEqual({ id: 1, name: "Ada" });
  });

  it("ignores malformed, duplicate and unmatched results without losing good slots", async () => {
    const client = testClient({
      fetch: async () =>
        jsonResponse({
          type: "ok",
          data: { id: 1, name: "Ada" },
          change: { tags: ["Version", "Users/1"] },
          refreshed: [
            null,
            { index: 0, data: "stale", fresh: { etag: "v1", tags: ["Version"] } },
            { index: 0 },
            { index: "1", data: "invalid" },
            { index: 1, data: null, fresh: { etag: "u1", tags: ["Users/1"] } },
            { index: 2, data: {}, fresh: { etag: "u2", tags: ["Users/2"] } },
            { index: 3, data: "missing tag" },
            { index: 4, data: "out of range" },
          ],
        }),
    });
    const result = await client.users.create.execute(input, {
      refresh: [
        client.version.at(null),
        client.users.get.at({ id: 1 }),
        client.users.get.at({ id: 2 }),
        client["space key"].at(null),
      ],
    });
    expect(result.refreshed).toStrictEqual([undefined, null, undefined, undefined]);
    expect(result.change?.tags).toEqual(["Version", "Users/1"]);
  });

  it("rejects a copied descriptor whose path no longer matches its output type", () => {
    const fetch = vi.fn(async () => jsonResponse({ type: "ok", data: null }));
    const client = testClient({ fetch });
    const copy = {
      ...client.version.at(null),
      path: ["users", "get"],
      input: { id: 1 },
    };
    expect(() => client.users.create.execute(input, { refresh: [copy] })).toThrow(
      /this rspc client/,
    );
    expect(fetch).not.toHaveBeenCalled();
  });

  it("rejects foreign descriptors before dispatch and checks the query context", () => {
    const fetch = vi.fn();
    const a = testClient({ fetch });
    const b = testClient({ fetch });
    expect(() => a.users.create.execute(input, { refresh: [b.version.at(null)] })).toThrow(
      /this rspc client/,
    );
    expect(fetch).not.toHaveBeenCalled();
    function types() {
      const c = contextClient({ fetch });
      const context = { auth: contextHeader("auth", "user") };
      void c.update.execute(
        input,
        // @ts-expect-error the mutation lacks the tenant key
        { context, refresh: [c.profile.at(null)] },
      );
      void c.update.execute(
        input,
        // @ts-expect-error the mutation requires context
        { refresh: [c.publicPing.at(null)] },
      );
      // @ts-expect-error outcomes require the same context as execution
      void c.update.outcome(input);
      // @ts-expect-error a query cannot issue a write
      void c.profile.outcome(null);
      // @ts-expect-error a refresh cannot require context the mutation lacks
      void c.update.outcome(input, { context, refresh: [c.profile.at(null)] });
      // @ts-expect-error only queries have descriptors
      a.users.create.at(input);
      // @ts-expect-error wrong external input
      a.users.get.at(1);
      void a.users.create.execute(
        input,
        // @ts-expect-error unbranded descriptor
        { refresh: [{ path: ["version"], input: null }] },
      );
    }
    expect(typeof types).toBe("function");
  });
});

describe("typed write outcomes", () => {
  const input = { name: "Ada" };

  it("keeps the original provider failure even if it looks like a server error", async () => {
    const cause = Object.freeze(new RspcFrameworkError("Internal", "local", 500));
    const fetch = vi.fn<FetchLike>();
    const fail = async (): Promise<never> => {
      throw cause;
    };
    const update = contextClient({ fetch }).update;
    const context = {
      auth: contextHeader("auth", { id: "alice", value: fail }),
    };
    const outcomes = await Promise.all([
      update.outcome(input, { context }),
      testClient({ fetch, headers: fail }).users.create.outcome(input),
    ]);
    for (const outcome of outcomes) {
      expect(outcome.write).toBe("rejected");
      if (outcome.write === "acknowledged") expect.unreachable();
      expect(outcome.failure.kind).toBe("provider");
      expect(outcome.failure.cause).toBe(cause);
    }
    await expect(update.mutate(input, { context })).rejects.toBe(cause);
    expect(fetch).not.toHaveBeenCalled();
  });

  it("rejects local validation and serialization before dispatch", async () => {
    const fetch = vi.fn<FetchLike>();
    const a = testClient({ fetch });
    const b = testClient({ fetch });
    const cause = new TypeError("cannot serialize");
    const unserializable = {
      ...input,
      toJSON() {
        throw cause;
      },
    };
    const outcome = await a.users.create.outcome(unserializable);
    if (outcome.write !== "rejected") expect.unreachable();
    expect(outcome.failure.kind).toBe("local");
    expect(outcome.failure.cause).toBe(cause);
    await expect(
      a.users.create.outcome(input, { refresh: [b.version.at(null)] }),
    ).resolves.toMatchObject({
      write: "rejected",
      failure: { kind: "local", cause: expect.any(TypeError) },
    });
    expect(fetch).not.toHaveBeenCalled();
  });

  it.each([
    ["NotFound", 404, "rejected"],
    ["MethodNotAllowed", 405, "rejected"],
    ["UnsupportedMediaType", 415, "rejected"],
    ["PayloadTooLarge", 413, "rejected"],
    ["BadInput", 400, "rejected"],
    ["ContextHeader", 401, "rejected"],
    ["Unavailable", 503, "rejected"],
    ["Internal", 500, "unknown"],
    ["Timeout", 504, "unknown"],
    ["FutureCode", 400, "unknown"],
    ["BadInput", 500, "unknown"],
  ] as const)("classifies %s (%i) from a decoded HTTP envelope", async (code, status, write) => {
    const fetch = vi.fn(async () =>
      jsonResponse({ type: "failure", code, message: "opaque" }, status),
    );
    await expect(testClient({ fetch }).users.create.outcome(input)).resolves.toMatchObject({
      write,
      failure: { kind: "framework", code, status },
    });
    expect(fetch).toHaveBeenCalledOnce();
  });

  it("preserves typed application failures without assuming rollback", async () => {
    const domain = await testClient({
      fetch: async () => jsonResponse({ type: "error", error: { code: "EmptyName" } }, 422),
    }).users.create.outcome(input);
    expect(domain.write).toBe("unknown");
    if (domain.write === "acknowledged" || domain.failure.kind !== "domain") expect.unreachable();
    expectTypeOf(domain.failure.error).toEqualTypeOf<AppError>();
    expect(domain.failure.error).toEqual({ code: "EmptyName" });

    const middleware = await contextClient({
      fetch: async () =>
        jsonResponse({ type: "middleware_error", error: { code: "Expired" } }, 401),
    }).update.outcome(input, {
      context: { auth: contextHeader("auth", "alice") },
    });
    expect(middleware.write).toBe("unknown");
    if (middleware.write === "acknowledged" || middleware.failure.kind !== "middleware")
      expect.unreachable();
    expectTypeOf(middleware.failure.error).toEqualTypeOf<AuthMwError>();
    expect(middleware.failure.error).toEqual({ code: "Expired" });
  });

  it("never replays when the write runs and the reply is lost", async () => {
    let writes = 0;
    const cause = new Error("disconnected");
    const client = testClient({
      fetch: async () => {
        writes++;
        throw cause;
      },
    });
    const outcome = await client.users.create.outcome(input);
    expect(outcome.write).toBe("unknown");
    if (outcome.write === "acknowledged") expect.unreachable();
    expect(outcome.failure.kind).toBe("transport");
    expect(outcome.failure.cause).toBe(cause);
    expect(writes).toBe(1);
  });

  it("treats a failed body read as transport loss and a malformed envelope as a protocol failure", async () => {
    const cause = new Error("stream reset");
    const responses = [
      new Response(
        new ReadableStream({
          start(c) {
            c.error(cause);
          },
        }),
      ),
      jsonResponse("{", 503),
      jsonResponse({ type: "ok" }),
      jsonResponse({ type: "failure", code: "BadInput" }, 400),
      sseResponse([]),
    ];
    const fetch = vi.fn(async () => responses.shift()!);
    const create = testClient({ fetch }).users.create;
    const lost = await create.outcome(input);
    if (lost.write !== "unknown") expect.unreachable();
    expect(lost.failure.kind).toBe("transport");
    expect(lost.failure.cause).toBe(cause);
    for (let i = 0; i < 4; i++) {
      const invalid = await create.outcome(input);
      if (invalid.write !== "unknown") expect.unreachable();
      expect(invalid.failure.kind).toBe("protocol");
      expect(invalid.failure.cause).toBeInstanceOf(RspcTransportError);
    }
    expect(fetch).toHaveBeenCalledTimes(5);
  });

  it("keeps cancellation identity on either side of dispatch", async () => {
    const reason = Object.freeze({ reason: "stop" });
    const fetch = vi.fn<FetchLike>();
    const ac = new AbortController();
    const resolving = testClient({
      fetch,
      headers: () => new Promise(() => {}),
    }).users.create;
    const pending = resolving.outcome(input, { signal: ac.signal });
    ac.abort(reason);
    for (const cancelled of [
      await pending,
      await resolving.outcome(input, { signal: ac.signal }),
    ]) {
      if (cancelled.write !== "rejected") expect.unreachable();
      expect(cancelled.failure.kind).toBe("cancelled");
      expect(cancelled.failure.cause).toBe(reason);
    }
    expect(fetch).not.toHaveBeenCalled();

    for (const duringRead of [false, true]) {
      const controller = new AbortController();
      const abort = () => {
        controller.abort("caller reason");
        throw reason;
      };
      const client = testClient({
        fetch: async () => {
          if (!duringRead) return abort();
          const res = jsonResponse("unused");
          res.text = async () => abort();
          return res;
        },
      });
      const cancelled = await client.users.create.outcome(input, {
        signal: controller.signal,
      });
      if (cancelled.write !== "unknown") expect.unreachable();
      expect(cancelled.failure.kind).toBe("cancelled");
      expect(cancelled.failure.cause).toBe(reason);
    }
  });

  it("does not infer admission from a custom transport exception", async () => {
    const cause = new RspcFrameworkError("Unavailable", "custom", 503);
    const mutation = vi.fn(() => {
      throw cause;
    });
    const client = createClient<TestProcedures>({
      transport: {
        ...httpTransport({ url: "/rspc", subscriptions: subscriptions() }),
        mutation,
      },
    });
    const outcome = await client.users.create.outcome(input);
    if (outcome.write !== "unknown") expect.unreachable();
    expect(outcome.failure).toBe(cause);
    expect(mutation).toHaveBeenCalledOnce();
  });

  it("skips a pre-cancelled custom transport and accepts a resolved write", async () => {
    const data = { ...input, id: 1 };
    const mutation = vi.fn(async () => ({
      data,
      refreshed: [],
    }));
    const client = createClient<TestProcedures>({
      transport: {
        ...httpTransport({ url: "/rspc", subscriptions: subscriptions() }),
        mutation,
      },
    });
    const signal = AbortSignal.abort("cancelled");
    await expect(client.users.create.outcome(input, { signal })).resolves.toEqual({
      write: "rejected",
      failure: { kind: "cancelled", cause: signal.reason },
    });
    expect(mutation).not.toHaveBeenCalled();
    await expect(client.users.create.outcome(input)).resolves.toMatchObject({
      write: "acknowledged",
      result: { data },
    });
    expect(mutation).toHaveBeenCalledOnce();
  });

  it("does not use a wrapped HTTP call to prove the whole custom mutation was rejected", async () => {
    const http = httpTransport({
      url: "/rspc",
      subscriptions: subscriptions(),
      fetch: async () =>
        jsonResponse({ type: "failure", code: "Unavailable", message: "busy" }, 503),
    });
    const client = createClient<TestProcedures>({
      transport: {
        ...http,
        mutation: (...args) => http.mutation(...args),
      },
    });
    await expect(client.users.create.outcome(input)).resolves.toMatchObject({
      write: "unknown",
      failure: { kind: "framework", code: "Unavailable" },
    });
  });

  it("keeps a confirmed write and change metadata when optional reads fail or return duplicate slots", async () => {
    const data = { ...input, id: 1 };
    const change = { tags: ["Version", "Users"], evict: [] };
    const fetch = vi.fn(async () =>
      jsonResponse({
        type: "ok",
        data,
        change,
        refreshed: [
          { index: 0, data: "old", fresh: { etag: "v1", tags: ["Version"] } },
          { index: 0, data: "new", fresh: { etag: "v2", tags: ["Version"] } },
        ],
      }),
    );
    const client = testClient({ fetch });
    const outcome = await client.users.create.outcome(input, {
      refresh: [client.version.at(null), client.users.get.at({ id: 1 })],
    });
    if (outcome.write !== "acknowledged") expect.unreachable();
    expectTypeOf(outcome.result.data).toEqualTypeOf<typeof data>();
    expectTypeOf(outcome.result.refreshed).toEqualTypeOf<
      readonly [string | undefined, typeof data | null | undefined]
    >();
    expect(outcome.result).toStrictEqual({
      data,
      change,
      refreshed: [undefined, undefined],
    });
    expect(fetch).toHaveBeenCalledOnce();
  });
});

describe("application error messages", () => {
  for (const [type, kind, ctor] of [
    ["error", "domain", RspcDomainError],
    ["middleware_error", "middleware", RspcMiddlewareError],
  ] as const) {
    it(`preserves the ${kind} payload and message in unary and SSE errors`, async () => {
      const fallback = `rspc ${kind} error`;
      for (const [error, message] of [
        ["Unknown item", "Unknown item"],
        [{ code: 1, message: "Nope" }, "Nope"],
        [{ message: 5 }, fallback],
        [{ detail: { message: "private" } }, fallback],
        ["  ", fallback],
        [null, fallback],
      ] as const) {
        const frame = { type, error };
        const client = testClient({
          fetch: async (url) =>
            url.includes("events.ping")
              ? sseResponse([new TextEncoder().encode(`data: ${JSON.stringify(frame)}\n\n`)])
              : jsonResponse(frame, 422),
        });
        const unary = await client.version.query().catch((e) => e);
        const stream = await new Promise<unknown>((resolve) => {
          client.events.ping.subscribe(undefined, {
            onError: resolve,
            onData: () => {},
          });
        });
        for (const [actual, status] of [
          [unary, 422],
          [stream, 200],
        ] as const) {
          expect(actual).toBeInstanceOf(ctor);
          expect(actual).toMatchObject({ kind, status, message, error });
        }
      }
    });
  }
});

describe("generated operation manifest", () => {
  it("uses Rust's Serde samples for typed calls and inline refreshes", async () => {
    const path = ["todos", "get.tree"];
    const transport = httpTransport({
      url: "/rspc",
      queryMethod: "POST",
      subscriptions: subscriptions(),
      headers: { "x-tenant-id": "strip-me" },
      fetch: async (url, init) => {
        expect(init?.headers?.get("authorization")).toBe("Bearer alice");
        expect(init?.headers?.has("x-tenant-id")).toBe(false);
        const body = JSON.parse(String(init?.body));
        if (url === "/rspc/todos.get.tree") {
          expect(body).toEqual({ input: request });
          return jsonResponse({ type: "ok", data: response });
        }
        expect(url).toBe("/rspc/todos.save");
        expect(body).toEqual({
          input: null,
          refresh: [{ path, input: request }],
        });
        return jsonResponse({
          type: "ok",
          data: null,
          change: { tags: ["ManifestTag/Tree"] },
          refreshed: [
            { index: 0, data: response, fresh: { etag: "tree-1", tags: ["ManifestTag/Tree"] } },
          ],
        });
      },
    });
    const client = createClient({ transport, manifest });
    const context = {
      auth: contextHeader("auth", { id: "alice", value: () => "Bearer alice" }),
      tenant: null,
    };
    const read = client.todos["get.tree"];
    type Read = Procedures["todos"]["get.tree"];
    expectTypeOf(response).toExtend<Read["output"]>();
    const result = await read.query(request, { context });
    expectTypeOf(result).toEqualTypeOf<Read["output"]>();
    expect(result).toEqual(response);
    const saved = await client.todos.save.execute(null, {
      context,
      refresh: [read.at(request)],
    });
    expect(saved.refreshed).toEqual([response]);
    expect(clientRuntime(client).operation?.(["todos", "save"], "mutation")).toMatchObject({
      invalidates: true,
    });
    expect(clientRuntime(client).singleFlight).toEqual({
      queries: [path],
      mutations: [["todos", "save"]],
      nonInvalidatingMutations: [["plain"]],
    });
  });

  it("infers application types from codecs on a directional Rust manifest", async () => {
    type Read = Procedures["todos"]["get.tree"];
    const transport = httpTransport({
      url: "/rspc",
      queryMethod: "POST",
      subscriptions: subscriptions(),
      async fetch(_, init) {
        expect(JSON.parse(String(init?.body)).input).toEqual({
          value: { draft: "9007199254740993" },
          children: [],
        });
        return jsonResponse({ type: "ok", data: response });
      },
    });
    const codecs = {
      todos: {
        "get.tree": {
          input: {
            encode: (id: bigint): Read["input"] => ({
              value: { draft: u64.encode(id) },
              children: [],
            }),
          },
          output: {
            decode: (tree: Read["output"]) =>
              tree.children.map((child) => BigInt(child.value.count)),
          },
        },
      },
    } satisfies ProcedureCodecs<Procedures>;
    const client = createClient({ transport, manifest, codecs });
    const read = client.todos["get.tree"];
    const context = { auth: contextHeader("auth", "alice"), tenant: null };
    const values = await read.query(9007199254740993n, { context });
    expectTypeOf(values).toEqualTypeOf<bigint[]>();
    expect(values).toEqual([255n]);
    function invalidCalls() {
      // @ts-expect-error input is the application type
      read.at(request);
      // @ts-expect-error the bound codec must preserve required context
      void read.query(1n);
      createClient({
        transport,
        manifest,
        // @ts-expect-error the server accepts a tree, not a decimal string
        codecs: { todos: { "get.tree": { input: u64 } } },
      });
      createClient({
        transport,
        manifest,
        codecs: {
          todos: {
            "get.tree": {
              // @ts-expect-error the serialized tree has no draft field
              output: { decode: (tree: Read["input"]) => tree.value.draft },
            },
          },
        },
      });
    }
    expectTypeOf(invalidCalls).toBeFunction();
  });

  it("projects context before dispatching public subscriptions", () => {
    const subscription = vi.fn(() => ({ unsubscribe: vi.fn() }));
    const client = createClient({
      manifest,
      transport: { query: vi.fn(), mutation: vi.fn(), subscription },
    });
    client.events.subscribe(null, {
      // @ts-expect-error a dynamic caller supplied context to a public procedure
      context: { auth: contextHeader("auth", "alice") },
    });
    expect(subscription).toHaveBeenCalledWith(
      ["events"],
      null,
      expect.objectContaining({ context: undefined }),
    );
  });

  it("rejects version, path, kind and context mismatches before dispatch", () => {
    const fetch = vi.fn();
    const transport = httpTransport({ url: "/rspc", fetch, subscriptions: subscriptions() });
    const client = createClient({ transport, manifest });
    expect(() =>
      // @ts-expect-error unknown artifact version
      createClient({ transport, manifest: { ...manifest, schemaVersion: 99 } }),
    ).toThrow(/version/);
    // @ts-expect-error a dot inside a segment is not a namespace boundary
    expect(() => client.todos.get.tree.query(request)).toThrow(/Unknown/);
    // @ts-expect-error only queries have .at()
    expect(() => client.todos.save.at(null)).toThrow(/Unknown/);
    // @ts-expect-error required context is missing
    expect(() => client.todos["get.tree"].query(request)).toThrow(/auth/);
    // @ts-expect-error the serialized output lacks the input-only draft
    expect(() => client.todos["get.tree"].at(response)).not.toThrow();
    expect(fetch).not.toHaveBeenCalled();
  });

  it("allows unary-only createClient on a manifest containing subscriptions without wiring subscriptions()", async () => {
    const unaryTransport = httpTransport({
      url: "/rspc",
      fetch: async () => jsonResponse({ type: "ok", data: "ok" }),
    });
    const unary = createClient({ transport: unaryTransport, manifest });
    await expect(unary.plain.mutate(null)).resolves.toBe("ok");
    expect(() =>
      // @ts-expect-error unary-only manifest client forbids .subscribe()
      unary.events.subscribe(null),
    ).toThrow(RspcTransportError);
    expect(() =>
      // @ts-expect-error unary-only manifest client forbids .iterate()
      unary.events.iterate(null),
    ).toThrow(RspcTransportError);
  });
});

describe("withContext", () => {
  const transport = httpTransport({ url: "/rspc", subscriptions: subscriptions() });
  const options = { transport, contextHeaders: ctxHeaders };
  const root = createClient<
    ContextProcedures & {
      withContext: AuthProcedure<"query">;
      "feed.latest": Route<"query", null, string> & {
        context: { auth: ContextHeaderValue<"auth"> | null };
      };
    }
  >({
    ...options,
    procedureContext: [
      [
        ["profile"],
        [
          ["auth", true],
          ["tenant", false],
        ],
      ],
      [["update"], [["auth", true]]],
      [["feed"], [["auth", true]]],
      [["withContext"], [["auth", true]]],
      [["feed.latest"], [["auth", false]]],
    ],
  });
  const auth = contextHeader("auth", "alice");
  const tenant = contextHeader("tenant", "org");

  it("validates the manifest and provider names before dispatch", () => {
    expect(() => withContext(createClient<ContextProcedures>(options), { auth })).toThrow(
      "procedureContext",
    );
    // @ts-expect-error unknown binding
    expect(() => withContext(root, { auth, other: tenant })).toThrow("Unknown context");
    // @ts-expect-error wrong provider key
    expect(() => withContext(root, { auth: tenant })).toThrow("contextHeader");
    const view = withContext(root, { auth, tenant });
    // @ts-expect-error required even when overriding a bound key
    expect(() => view.profile.query(null, { context: { auth: null } })).toThrow("required");
    expect(() =>
      view.update.execute(
        { name: "test" },
        {
          refresh: [withContext(root, { auth }).withContext.at(null)],
        },
      ),
    ).toThrow("this rspc client");
  });

  it("keeps required arguments and full server refresh constraints", () => {
    function check(maybe: typeof auth | null, loading: typeof auth | undefined) {
      const partial = withContext(root, { auth });
      // @ts-expect-error nullable tenant still needs an explicit choice
      void partial.profile.query();
      void partial.profile.query(null, { context: { tenant: null } });
      const view = withContext(partial, { auth: undefined, tenant });
      void view.profile.query();
      view.feed.subscribe();
      void view.update.mutate({ name: "test" });
      void view.update.execute({ name: "test" }, { refresh: [view.withContext.at(null)] });
      void view.update.execute(
        { name: "test" },
        // @ts-expect-error the server's update does not supply tenant
        { refresh: [view.profile.at(null)] },
      );
      void withContext(root, { auth: maybe })["feed.latest"].query();
      // @ts-expect-error nullable provider cannot satisfy required auth
      withContext(root, { auth: maybe }).feed.subscribe();
      // @ts-expect-error possibly undefined provider does not bind auth
      withContext(root, { auth: loading }).feed.subscribe();
      // @ts-expect-error undeclared context is not a valid override
      void view.withContext.query(null, { context: { tenant } });
    }
    expect(typeof check).toBe("function");
  });
});

describe("procedure codecs", () => {
  type Routes = {
    id: Route<"query", string, string> & { middlewareError: string };
    text: Route<"query", string, string>;
    write: Route<"mutation", string, string>;
    events: Route<"subscription", string, string>;
  };
  const codecs = {
    id: { input: u64, output: u64, middlewareError: u64 },
    write: { input: u64 },
    events: { input: u64, output: u64 },
  } satisfies ProcedureCodecs<Routes>;
  const make = (fetch: FetchLike) =>
    createClient<Routes, typeof codecs>({
      codecs,
      transport: httpTransport({ url: "/rpc", fetch, subscriptions: subscriptions() }),
    });

  it("checks application types and rejects invalid IDs before sending", async () => {
    const fetch = vi.fn();
    const client = make(fetch);
    const bad: ProcedureCodecs<Routes> = {
      // @ts-expect-error a number decoder cannot handle string wire output
      text: { output: { decode: (wire: number) => wire } },
    };
    expect(bad).toBeDefined();
    // @ts-expect-error even a decimal string is not an application bigint
    await expect(client.id.query("1")).rejects.toThrow();
    await expect(client.write.mutate(1n << 64n)).rejects.toThrow();
    expect(() => client.id.at(-1n)).toThrow();
    await new Promise<void>((resolve) => {
      const sub = client.events.subscribe(-1n, {
        onError(error) {
          expect(error.kind).toBe("transport");
          sub.unsubscribe();
          resolve();
        },
      });
    });
    expect(fetch).not.toHaveBeenCalled();
  });

  it("keeps ordinary strings and valid slots when another slot fails to decode", async () => {
    const date = "2030-01-01T00:00:00Z";
    const client = make(async (_, init) => {
      const { input } = JSON.parse(String(init?.body));
      expect(input).toBe("42");
      return jsonResponse({
        type: "ok",
        data: date,
        change: { tags: ["Item"] },
        refreshed: [
          { index: 0, data: "-1", fresh: { etag: "e0", tags: ["Item"] } },
          { index: 1, data: "42", fresh: { etag: "e1", tags: ["Item"] } },
          { index: 2, data: "42", fresh: { etag: "e2", tags: ["Item"] } },
        ],
      });
    });
    const report = vi.fn();
    vi.stubGlobal("reportError", report);
    try {
      const requests = [client.id.at(1n), client.text.at(date), client.id.at(42n)];
      const pending = client.write.execute(42n, { refresh: requests });
      requests.length = 0;
      const result = await pending;
      expect(result.data).toBe(date);
      expect(result.refreshed).toStrictEqual([undefined, "42", 42n]);
      expect(report).toHaveBeenCalledOnce();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it.each([true, false])("closes invalid codec streams once (synchronous: %s)", async (sync) => {
    const unsubscribe = vi.fn();
    const client = createClient<Routes, typeof codecs>({
      codecs,
      transport: {
        ...httpTransport({ url: "/rpc" }),
        subscription(_, __, opts) {
          const fail = () => opts?.onData?.("00");
          if (sync) fail();
          else queueMicrotask(fail);
          return { unsubscribe };
        },
      },
    });
    const events = client.events.iterate(1n);
    await expect(events.next()).rejects.toBeInstanceOf(RspcTransportError);
    expect(unsubscribe).toHaveBeenCalledOnce();
  });

  it("checks required results, typed errors and subscription frames", async () => {
    await expect(
      make(async () => jsonResponse({ type: "ok", data: 1 })).id.query(1n),
    ).rejects.toBeInstanceOf(RspcTransportError);
    await expect(
      make(async () => jsonResponse({ type: "middleware_error", error: "1" }, 403)).id.query(1n),
    ).rejects.toMatchObject({ kind: "middleware", status: 403, error: 1n });
    const values: bigint[] = [];
    const client = make(async (url) => {
      expect(decodeURIComponent(url)).toContain('input="1"');
      return sseResponse([
        new TextEncoder().encode(
          'data: {"type":"ok","data":"2"}\n\ndata: {"type":"ok","data":"02"}\n\ndata: {"type":"ok","data":"3"}\n\ndata: {"type":"done"}\n\n',
        ),
      ]);
    });
    await new Promise<void>((resolve, reject) => {
      client.events.subscribe(1n, {
        onData: (v) => values.push(v),
        onComplete: () => reject(new Error("expected invalid frame")),
        onError: (e) => {
          expect(e.kind).toBe("transport");
          resolve();
        },
      });
    });
    expect(values).toEqual([2n]);
  });
});

describe("tryMutation, output-codec change preservation, and admission rejection", () => {
  const json = (body: unknown, status = 200) =>
    new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });

  it("classifies unanswered transport/5xx failures separately from answered domain/middleware/provider errors", async () => {
    type P = {
      write: {
        kind: "mutation";
        input: { name: string };
        output: { ok: boolean };
        error: { code: "Invalid" };
        middlewareError: { code: "Unauthorized" };
        context: { auth: ContextHeaderValue<"auth"> };
      };
    };
    type Mode = "drop" | "500" | "504" | "422" | "401" | "503" | "503-change";
    let mode: Mode = "drop";
    const providerBoom = new Error("token expired");
    const headerBoom = new Error("headers failed");
    let failContext = false;
    let failHeaders = false;
    const change = { scope: "s1", from: "e1:0", rev: "e1:1", tags: ["T"], evict: [] };
    const responses: Record<Exclude<Mode, "drop">, () => Response> = {
      "500": () => json({ type: "failure", code: "Internal", message: "boom" }, 500),
      "504": () => json({ type: "failure", code: "Timeout", message: "slow" }, 504),
      "422": () => json({ type: "error", error: { code: "Invalid" } }, 422),
      "401": () => json({ type: "middleware_error", error: { code: "Unauthorized" } }, 401),
      "503": () => json({ type: "failure", code: "Unavailable", message: "busy" }, 503),
      "503-change": () =>
        json({ type: "failure", code: "Unavailable", message: "busy", change }, 503),
    };
    const root = createClient<P>({
      contextHeaders: { auth: "authorization" },
      procedureContext: [[["write"], [["auth", true]]]],
      transport: httpTransport({
        url: "http://test/rpc",
        headers: () => {
          if (failHeaders) throw headerBoom;
          return {};
        },
        async fetch() {
          if (mode === "drop") throw new TypeError("socket closed");
          return responses[mode]();
        },
      }),
    });
    const view = withContext(root, {
      auth: contextHeader("auth", {
        id: "alice",
        value: () => {
          if (failContext) throw providerBoom;
          return "Bearer alice";
        },
      }),
    });
    const rt = clientRuntime(view);
    const runTry = () =>
      rt.tryMutation(["write"], { name: "a" }, { context: rt.resolveContext(["write"]) });

    for (const [m, unanswered, write, rev] of [
      ["drop", true, "unknown", undefined],
      ["500", true, "unknown", undefined],
      ["504", true, "unknown", undefined],
      ["422", false, "unknown", undefined],
      ["401", false, "unknown", undefined],
      ["503", false, "rejected", undefined],
      ["503-change", true, "unknown", "e1:1"],
    ] as const) {
      mode = m;
      const res = await runTry();
      expect(res.ok).toBe(false);
      if (!res.ok)
        expect([res.unanswered, res.error.write, res.change?.rev]).toEqual([
          unanswered,
          write,
          rev,
        ]);
    }

    // 503 without change is admission-rejected; 503 with committed change is unknown.
    mode = "503";
    expect((await view.write.outcome({ name: "a" })).write).toBe("rejected");
    mode = "503-change";
    expect((await view.write.outcome({ name: "a" })).write).toBe("unknown");

    // Context provider throw (CTX-07) vs transport headers() throw.
    failContext = true;
    const ctxFail = await runTry();
    expect(ctxFail.ok).toBe(false);
    if (!ctxFail.ok) {
      expect([
        ctxFail.unanswered,
        ctxFail.error.write,
        ctxFail.error instanceof RspcTransportError,
        ctxFail.error.cause,
      ]).toEqual([false, "rejected", true, providerBoom]);
    }
    expect(await view.write.outcome({ name: "a" })).toEqual({
      write: "rejected",
      failure: { kind: "provider", cause: providerBoom },
    });
    failContext = false;

    failHeaders = true;
    const hdr = await runTry();
    expect(hdr.ok).toBe(false);
    if (!hdr.ok) {
      expect([
        hdr.unanswered,
        hdr.error.write,
        hdr.error instanceof RspcTransportError,
        hdr.error.cause,
      ]).toEqual([false, "rejected", true, headerBoom]);
    }
    expect(await view.write.outcome({ name: "a" })).toEqual({
      write: "rejected",
      failure: { kind: "provider", cause: headerBoom },
    });
  });

  it("preserves committed change/evict on RspcTransportError when an output codec throws, and keeps answered 422/401 non-unanswered when error codecs throw", async () => {
    type P = {
      revoke: {
        kind: "mutation";
        input: null;
        output: string;
        error: string;
        middlewareError: string;
      };
    };
    const codecs = {
      revoke: { output: u64, error: u64, middlewareError: u64 },
    } satisfies ProcedureCodecs<P>;
    const change = { scope: "s1", from: "e1:0", rev: "e1:1", tags: [], evict: ["Secret"] };
    let reply = () => json({ type: "ok", data: "not-a-u64", change });
    const client = createClient<P, typeof codecs>({
      codecs,
      transport: httpTransport({ url: "http://test/rpc", fetch: async () => reply() }),
    });
    const res = await clientRuntime(client).tryMutation(["revoke"], null);
    expect(res.ok).toBe(false);
    if (!res.ok) {
      expect([
        res.error instanceof RspcTransportError,
        (res.error as RspcTransportError).change,
        res.change,
      ]).toEqual([true, change, change]);
    }
    for (const [body, status] of [
      [{ type: "error", error: "bad-u64" }, 422],
      [{ type: "middleware_error", error: "bad-u64" }, 401],
    ] as const) {
      reply = () => json(body, status);
      const errRes = await clientRuntime(client).tryMutation(["revoke"], null);
      expect(errRes.ok).toBe(false);
      if (!errRes.ok) {
        expect([errRes.error instanceof RspcTransportError, errRes.unanswered]).toEqual([
          true,
          false,
        ]);
      }
    }
  });
});

describe("result-derived single-flight offers (.fromResult())", () => {
  const json = (body: unknown, status = 200) =>
    new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });

  type ResultProcs = {
    todos: {
      byId: { kind: "query"; input: number; output: { id: number; title: string }; error: never };
      byWideId: { kind: "query"; input: string; output: { id: string }; error: never };
      list: { kind: "query"; input: { page: number }; output: number[]; error: never };
      create: { kind: "mutation"; input: { title: string }; output: { id: number }; error: never };
      createNested: {
        kind: "mutation";
        input: null;
        output: { todo: { id: number } };
        error: never;
      };
      createWide: { kind: "mutation"; input: null; output: { item: { id: string } }; error: never };
      createScalar: { kind: "mutation"; input: null; output: number; error: never };
    };
  };

  it("serializes `from` offers, mixes with `.at()`, decodes u64 codecs, and validates bounds", async () => {
    const codecs = {
      todos: {
        byWideId: {
          input: u64,
          output: { decode: (w: { id: string }) => ({ id: u64.decode(w.id) }) },
        },
        createWide: {
          output: {
            decode: (w: { item: { id: string } }) => ({ item: { id: u64.decode(w.item.id) } }),
          },
        },
      },
    } satisfies ProcedureCodecs<ResultProcs>;

    const bodies: unknown[] = [];
    let nextReply: () => Response = () => json({ type: "ok", data: { id: 1 } });
    const client = createClient<ResultProcs, typeof codecs>({
      codecs,
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async (_url, init) => {
          bodies.push(JSON.parse(String(init?.body)));
          return nextReply();
        },
      }),
    });

    // 1. Mix `.fromResult("id")` and `.at({ page: 1 })`
    nextReply = () =>
      json({
        type: "ok",
        data: { id: 42 },
        change: { tags: ["Todos/List"] },
        refreshed: [
          { index: 0, input: 42, data: { id: 42, title: "created" } },
          { index: 1, data: [42], fresh: { etag: "list-1", tags: ["Todos/List"] } },
        ],
      });
    const res = await client.todos.create.execute(
      { title: "created" },
      { refresh: [client.todos.byId.fromResult("id"), client.todos.list.at({ page: 1 })] },
    );
    expect(bodies[0]).toEqual({
      input: { title: "created" },
      refresh: [
        { path: ["todos", "byId"], from: ["id"] },
        { path: ["todos", "list"], input: { page: 1 } },
      ],
    });
    expect(res.data).toEqual({ id: 42 });
    expect(res.refreshed).toEqual([{ id: 42, title: "created" }, [42]]);

    // 2. Wire codecs (`u64` / `bigint`) with nested `.fromResult("item", "id")`
    const wide = "9007199254740993";
    nextReply = () =>
      json({
        type: "ok",
        data: { item: { id: wide } },
        refreshed: [{ index: 0, input: wide, data: { id: wide } }],
      });
    const wideRes = await client.todos.createWide.execute(null, {
      refresh: [client.todos.byWideId.fromResult("item", "id")],
    });
    expect(wideRes.data.item.id).toBe(9007199254740993n);
    expect(wideRes.refreshed[0]?.id).toBe(9007199254740993n);

    // 3. Bare scalar `.fromResult()`
    nextReply = () =>
      json({
        type: "ok",
        data: 7,
        refreshed: [{ index: 0, input: 7, data: { id: 7, title: "seven" } }],
      });
    const scalarRes = await client.todos.createScalar.execute(null, {
      refresh: [client.todos.byId.fromResult()],
    });
    expect(scalarRes.refreshed[0]).toEqual({ id: 7, title: "seven" });

    // 4. Rejects malformed/out-of-bounds echoed slots and evicting writes
    for (const bad of [
      {
        type: "ok",
        data: { id: 1 },
        refreshed: [{ index: 0, input: "x".repeat(257), data: { id: 1, title: "a" } }],
      },
      {
        type: "ok",
        data: { id: 1 },
        refreshed: [{ index: 0, input: "€".repeat(86), data: { id: 1, title: "a" } }],
      },
      {
        type: "ok",
        data: { id: 1 },
        refreshed: [{ index: 0, input: 9007199254740992, data: { id: 1, title: "a" } }],
      },
      { type: "ok", data: { id: 1 }, refreshed: [{ index: 0, input: 1, unchanged: true }] },
      {
        type: "ok",
        data: { id: 1 },
        refreshed: [{ index: 0, input: 1, data: { id: 1, title: "a" }, pages: [] }],
      },
      { type: "ok", data: { id: 1 }, refreshed: [{ index: 0, data: { id: 1, title: "a" } }] },
      {
        type: "ok",
        data: { id: 1 },
        change: { tags: [], evict: ["Secret"] },
        refreshed: [{ index: 0, input: 1, data: { id: 1, title: "a" } }],
      },
    ]) {
      nextReply = () => json(bad);
      const r = await client.todos.create.execute(
        { title: "bad" },
        { refresh: [client.todos.byId.fromResult("id")] },
      );
      expect(r.refreshed[0]).toBeUndefined();
    }

    // 5. Runtime validation of `.fromResult` arguments and foreign client offers
    const fromResult = client.todos.byId.fromResult as (...args: unknown[]) => unknown;
    expect(() => fromResult("a", "b", "c", "d", "e")).toThrow(TypeError);
    expect(() => fromResult("")).toThrow(TypeError);
    expect(() => fromResult(123)).toThrow(TypeError);

    const other = createClient<ResultProcs>({
      transport: httpTransport({ url: "http://test/rpc", fetch: async () => nextReply() }),
    });
    expect(() =>
      client.todos.create.execute(
        { title: "foreign" },
        { refresh: [other.todos.byId.fromResult("id")] },
      ),
    ).toThrow(TypeError);

    // 6. Compile-time type checks (verified by tsc --noEmit)
    if (false as boolean) {
      void client.todos.create.execute(
        { title: "x" },
        // @ts-expect-error -- missing property on mutation wire result
        { refresh: [client.todos.byId.fromResult("missing")] },
      );
      // @ts-expect-error -- non-scalar query input cannot use fromResult
      void client.todos.list.fromResult("id");
    }
  });
});
