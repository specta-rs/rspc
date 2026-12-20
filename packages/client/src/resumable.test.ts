import { afterEach, describe, expect, it, vi } from "vitest";

import {
  createClient,
  type FetchLike,
  httpTransport,
  type ProcedureCodecs,
  RspcFrameworkError,
  RspcTransportError,
} from "./index";
import { connectChangeFeed, subscriptions } from "./sse";

type FeedError = { code: "CursorExpired" };

type ResumableProcedures = {
  feed: {
    kind: "subscription";
    input: string;
    output: string;
    error: FeedError;
    resumable: true;
  };
  plain: {
    kind: "subscription";
    input: number;
    output: number;
    error: FeedError;
  };
};

const DONE = 'data: {"type":"done"}\n\n';
const ok = (data: string) => `data: {"type":"ok","data":"${data}"}\n\n`;

/** An SSE response whose body arrives whole, or one byte per chunk when `bytewise`. */
function sse(wire: string, bytewise = false): Response {
  const bytes = new TextEncoder().encode(wire);
  const chunks = bytewise ? Array.from(bytes, (b) => new Uint8Array([b])) : [bytes];
  const body = new ReadableStream<Uint8Array>({
    pull(controller) {
      const chunk = chunks.shift();
      if (chunk) controller.enqueue(chunk);
      else controller.close();
    },
  });
  return new Response(body, { headers: { "Content-Type": "text/event-stream" } });
}

function transportFor(fetch: FetchLike, method?: "GET" | "POST", headers?: Record<string, string>) {
  return httpTransport({
    url: "http://test/rspc",
    fetch,
    headers,
    subscriptions: subscriptions({ method }),
  });
}

function makeClient(...args: Parameters<typeof transportFor>) {
  return createClient<ResumableProcedures>({ transport: transportFor(...args) });
}

type FeedClient = Pick<ReturnType<typeof makeClient>, "feed">;
type FeedOptions = NonNullable<Parameters<FeedClient["feed"]["subscribe"]>[1]>;

/** Subscribe to `feed` until it ends. Resolves with the terminal error, or `null` on completion. */
function run(client: FeedClient, opts: FeedOptions = {}): Promise<unknown> {
  return new Promise((resolve) => {
    client.feed.subscribe("r", { ...opts, onComplete: () => resolve(null), onError: resolve });
  });
}

describe("resumable subscriptions (@rspc/client)", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("gates lastEventId and onEventId at the type level to resumable subscriptions", () => {
    const client = makeClient(async () => sse(""));
    const checks = [
      () => client.feed.subscribe("room", { lastEventId: "1", onEventId: () => {} }),
      () => client.feed.iterate("room", { lastEventId: "1" }),
      // @ts-expect-error non-resumable subscription must not accept lastEventId
      () => client.plain.subscribe(1, { lastEventId: "1" }),
      // @ts-expect-error non-resumable subscription must not accept onEventId
      () => client.plain.subscribe(1, { onEventId: () => {} }),
      // @ts-expect-error non-resumable iterate must not accept lastEventId
      () => client.plain.iterate(1, { lastEventId: "1" }),
    ];
    expect(checks).toHaveLength(5);
  });

  it("sends Last-Event-ID on GET and POST and strips manual Last-Event-ID headers", async () => {
    const seen: (string | null)[] = [];
    const fetch: FetchLike = async (_url, init) => {
      seen.push(new Headers(init?.headers).get("Last-Event-ID"));
      return sse(DONE);
    };
    const get = makeClient(fetch, "GET", { "Last-Event-ID": "spoof-transport" });
    const valid = "tenant_1:seq-42/a.b~c+d=e";

    const errors = [
      // Spoofed transport and per-call headers are stripped when `lastEventId` is omitted.
      await run(get, { headers: { "last-event-id": "spoof-call" } }),
      // A valid `lastEventId` overrides any manual header.
      await run(get, { headers: { "Last-Event-ID": "spoof-call" }, lastEventId: valid }),
      await run(makeClient(fetch, "POST"), { lastEventId: "post-99" }),
    ];
    // iterate() also forwards lastEventId.
    await Array.fromAsync(get.feed.iterate("r", { lastEventId: "iter-7" }));

    expect(errors).toEqual([null, null, null]);
    expect(seen).toEqual([null, valid, "post-99", "iter-7"]);
  });

  it("rejects invalid outgoing lastEventId locally with BadInput without calling fetch", async () => {
    const fetch = vi.fn<FetchLike>();
    const client = makeClient(fetch);
    for (const bad of ["", " 1", "1 ", "a b", "a\nb", "a,b", "a\0b", "é", "x".repeat(1025)]) {
      const err = await run(client, { lastEventId: bad });
      expect(err, `bad id ${JSON.stringify(bad)}`).toBeInstanceOf(RspcFrameworkError);
      expect(err).toMatchObject({ kind: "framework", code: "BadInput", status: 0 });
    }
    expect(fetch).not.toHaveBeenCalled();
  });

  it("delivers tracked, untracked, duplicate IDs, BOM and 1-byte splits in strict onData -> onEventId order", async () => {
    const maxId = "k".repeat(1024);
    const wire =
      "\uFEFF" +
      `id: a\r\ndata: {"type":"ok","data":"1"}\r\n\r\n` +
      ok("ephemeral") +
      `id: a\rdata: {"type":"ok","data":"dup"}\r\r` +
      `id: ${maxId}\n${ok("max")}` +
      `id: a\n${ok("replayed")}` +
      DONE;

    const log: string[] = [];
    const err = await run(
      makeClient(async () => sse(wire, true)),
      {
        onData: (v) => log.push(`data:${v}`),
        onEventId: (id) => log.push(`id:${id === maxId ? "MAX" : id}`),
      },
    );

    expect(err).toBeNull();
    expect(log).toEqual([
      "data:1",
      "id:a",
      "data:ephemeral",
      "data:dup",
      "id:a",
      "data:max",
      "id:MAX",
      "data:replayed",
      "id:a",
    ]);
  });

  it("rejects every malformed SSE id: or terminal id: as non-reconnectable transport error without poisoning onEventId", async () => {
    const cases: [label: string, block: string][] = [
      ["empty id:", `id:\n${ok("x")}`],
      ["empty id: with space", `id: \n${ok("x")}`],
      ["bare id without colon", `id\n${ok("x")}`],
      ["leading space in id", `id:  1\n${ok("x")}`],
      ["trailing space in id", `id: 1 \n${ok("x")}`],
      ["internal space in id", `id: a b\n${ok("x")}`],
      ["comma in id", `id: a,b\n${ok("x")}`],
      ["semicolon in id", `id: a;b\n${ok("x")}`],
      ["non-ASCII in id", `id: é\n${ok("x")}`],
      ["NUL in id", `id: a\0b\n${ok("x")}`],
      ["valid id followed by NUL id", `id: good\nid: bad\0nul\n${ok("x")}`],
      ["duplicate id in one block", `id: 1\nid: 2\n${ok("x")}`],
      ["oversized 1025-byte id", `id: ${"a".repeat(1025)}\n${ok("x")}`],
      ["id-only block without data", `id: 1\n\n${DONE}`],
      ["id on done frame", `id: 1\n${DONE}`],
      ["id on domain error", 'id: 1\ndata: {"type":"error","error":{"code":"CursorExpired"}}\n\n'],
      ["id on middleware_error", 'id: 1\ndata: {"type":"middleware_error","error":"denied"}\n\n'],
      [
        "id on failure",
        'id: 1\ndata: {"type":"failure","code":"Unavailable","message":"down"}\n\n',
      ],
    ];

    for (const [label, block] of cases) {
      for (const bytewise of [false, true]) {
        const ids: string[] = [];
        const err = await run(
          makeClient(async () => sse(`id: safe\n${ok("first")}${block}`, bytewise)),
          { onEventId: (id) => ids.push(id) },
        );
        const hint = `${label} (bytewise=${bytewise})`;
        expect(err, hint).toBeInstanceOf(RspcTransportError);
        expect(err, hint).toMatchObject({ kind: "transport", reconnectable: false });
        // Only the safe frame prior to the malformed block ever advanced onEventId.
        expect(ids, hint).toEqual(["safe"]);
      }
    }
  });

  it("never invokes onEventId when codec decoding fails or onData throws", async () => {
    const fetch: FetchLike = async () => sse(`id: 1\n${ok("ok")}id: 2\n${ok("bad")}`);
    const ids: string[] = [];
    const onEventId = (id: string) => ids.push(id);

    // 1. Codec decode failure on item 2 must NOT call onEventId("2").
    const codecs = {
      feed: {
        output: {
          decode(raw: unknown): string {
            if (raw === "bad") throw new Error("decode failed");
            return String(raw);
          },
        },
      },
    } satisfies ProcedureCodecs<ResumableProcedures>;
    const codecClient = createClient<ResumableProcedures, typeof codecs>({
      codecs,
      transport: transportFor(fetch),
    });
    expect(await run(codecClient, { onEventId })).toBeInstanceOf(RspcTransportError);
    expect(ids).toEqual(["1"]);

    // 2. Throwing onData on item 2 stops the stream and must NOT call onEventId("2").
    const reportError = vi.fn();
    vi.stubGlobal("reportError", reportError);
    ids.length = 0;
    makeClient(fetch).feed.subscribe("r", {
      onData(v) {
        if (v === "bad") throw new Error("boom");
      },
      onEventId,
    });
    await vi.waitFor(() => expect(reportError.mock.calls).toEqual([[new Error("boom")]]));
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(ids).toEqual(["1"]);
  });

  it("handles waitForDemand rejection cleanly without unhandled promise rejection", async () => {
    const err = await new Promise<unknown>((resolve) => {
      transportFor(async () => sse(`id: 1\n${ok("a")}`)).subscription(["feed"], "r", {
        waitForDemand: async () => {
          throw new Error("demand broke");
        },
        onError: resolve,
      });
    });
    expect(err).toBeInstanceOf(RspcTransportError);
  });

  it("enforces eager oversized id and single-chunk change-feed buffer cap over HTTP streams", async () => {
    const eagerErr = await run(
      makeClient(async () => {
        const body = new ReadableStream<Uint8Array>({
          start(c) {
            c.enqueue(new TextEncoder().encode(`id: ${"a".repeat(1025)}`));
          },
        });
        return new Response(body, { headers: { "Content-Type": "text/event-stream" } });
      }),
    );
    expect(eagerErr).toBeInstanceOf(RspcTransportError);
    expect(eagerErr).toMatchObject({ reconnectable: false });

    const feedErr = await new Promise<unknown>((resolve) => {
      const sub = connectChangeFeed({
        url: "http://test/rspc",
        maxSseBufferSize: 64,
        reconnect: false,
        fetch: async () =>
          sse(`event: change\ndata: {"rev":"1","tags":["${"x".repeat(200)}"]}\n\n`),
        onError(err) {
          sub.unsubscribe();
          resolve(err);
        },
      });
    });
    expect(feedErr).toBeInstanceOf(RspcTransportError);
    expect((feedErr as { cause?: Error }).cause?.message).toContain("SSE buffer exceeded limit");
  });
});
