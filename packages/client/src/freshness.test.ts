import { describe, expect, it } from "vitest";

import { decodeError } from "./codec";
import {
  type ChangeFeedEvent,
  clientRuntime,
  contextHeader,
  createClient,
  decodeEnvelope,
  httpTransport,
  mutationResult,
  parseChangeFeedEvent,
  parseRevision,
  queryResult,
  RspcDomainError,
  RspcFrameworkError,
  RspcMiddlewareError,
  RspcTransportError,
  tagsHit,
  withContext,
} from "./index";
import { tagMatches } from "./protocol";
import { subscriptions } from "./sse";

describe("freshness tag & revision primitives", () => {
  it("matches hierarchical slash-delimited prefixes without separator spoofing [FRESH-04]", () => {
    expect(tagMatches("Todo", "Todo")).toBe(true);
    expect(tagMatches("Todo", "Todo/42")).toBe(true);
    expect(tagMatches("Todo/42", "Todo")).toBe(true);
    expect(tagMatches("Todo", "Todo/42/comments")).toBe(true);
    expect(tagMatches("*", "Anything/1")).toBe(true);
    expect(tagMatches("Anything/1", "*")).toBe(true);

    expect(tagMatches("Todo", "TodoList")).toBe(false);
    expect(tagMatches("Todo/a%2Fb", "Todo/a")).toBe(false);
    expect(tagsHit(["AppTag/Todos/Id/1"], ["AppTag/Todos"])).toBe(true);
    expect(tagsHit(["AppTag/Todos/Id/1"], ["AppTag/Profile/1"])).toBe(false);
  });

  it("parses <epoch>:<seq> revisions with strict epoch & safe-integer bounds [FRESH-01]", () => {
    expect(parseRevision("abc_123-Z:0")).toEqual({ epoch: "abc_123-Z", seq: 0 });
    expect(parseRevision("abc123:42")).toEqual({ epoch: "abc123", seq: 42 });
    expect(parseRevision(`ep:${Number.MAX_SAFE_INTEGER}`)).toEqual({
      epoch: "ep",
      seq: Number.MAX_SAFE_INTEGER,
    });
    expect(parseRevision("bad")).toBeUndefined();
    expect(parseRevision(":1")).toBeUndefined();
    expect(parseRevision("e:-1")).toBeUndefined();
    expect(parseRevision("a/b:1")).toBeUndefined();
    expect(parseRevision("a b:1")).toBeUndefined();
    expect(parseRevision("a:1:2")).toBeUndefined();
    expect(parseRevision("e1:9007199254740992")).toBeUndefined();
  });
});

describe("freshness envelope decoding & httpTransport", () => {
  it("decodes unchanged query envelopes only on conditional calls, and decodes change events + infinite SFM pages [FRESH-02][FRESH-06][FRESH-07]", () => {
    const rejected = decodeEnvelope(
      {
        type: "ok",
        unchanged: true,
        fresh: { scope: "org:1", rev: "ep:3", tags: ["AppTag/Todos"], etag: "abc123" },
      },
      200,
      false,
    );
    expect(rejected).toBeInstanceOf(RspcTransportError);

    const unchanged = decodeEnvelope(
      {
        type: "ok",
        unchanged: true,
        fresh: {
          scope: "org:1",
          rev: "ep:3",
          tags: ["AppTag/Todos"],
          etag: "abc123",
        },
      },
      200,
      false,
      true,
    );
    expect(unchanged).not.toBeInstanceOf(Error);
    if (unchanged instanceof Error) throw unchanged;
    expect(queryResult(unchanged)).toEqual({
      unchanged: true,
      fresh: {
        scope: "org:1",
        rev: "ep:3",
        tags: ["AppTag/Todos"],
        etag: "abc123",
      },
    });

    const mutEnv = decodeEnvelope(
      {
        type: "ok",
        data: { id: 1 },
        change: {
          scope: "org:1",
          from: "ep:3",
          rev: "ep:4",
          tags: ["AppTag/Todos/Id/1"],
        },
        refreshed: [
          {
            index: 0,
            unchanged: true,
            fresh: { tags: ["AppTag/Todos"], etag: "cnt-1" },
          },
          {
            index: 1,
            pages: [
              { unchanged: true, etag: "p0" },
              { data: { items: [1] }, etag: "p1-new" },
            ],
            fresh: {
              scope: "org:1",
              rev: "ep:4",
              tags: ["AppTag/Todos"],
              etag: "combo",
            },
          },
          {
            // Unmatched untagged offer MUST be ignored (no over-broad fallback).
            index: 2,
            data: "should-not-match",
          },
        ],
      },
      200,
      false,
    );
    if (mutEnv instanceof Error) throw mutEnv;
    const res = mutationResult(mutEnv, [
      { path: ["todos", "count"], input: null, etag: "cnt-1", slots: [0] },
      {
        path: ["todos", "list"],
        input: { cursor: null },
        pages: 2,
        etags: ["p0", "p1"],
        slots: [1],
      },
      { path: ["other", "get"], input: null, slots: [2] },
    ]);
    expect(res.change?.rev).toBe("ep:4");
    expect(res.refreshed).toEqual([
      {
        index: 0,
        unchanged: true,
        fresh: { tags: ["AppTag/Todos"], etag: "cnt-1" },
      },
      {
        index: 1,
        pages: [
          { unchanged: true, etag: "p0" },
          { data: { items: [1] }, etag: "p1-new" },
        ],
        fresh: {
          scope: "org:1",
          rev: "ep:4",
          tags: ["AppTag/Todos"],
          etag: "combo",
        },
      },
    ]);
  });

  it("sends X-Rspc-Etag only on queryFresh, rejects unexpected unchanged on plain query(), and lets evict dominate hints [FRESH-02][FRESH-05]", async () => {
    const seen: { url: string; headers: Headers; body?: string }[] = [];
    const transport = httpTransport({
      url: "http://example.test/rpc",
      fetch: async (input, init) => {
        seen.push({
          url: input,
          headers: init?.headers ?? new Headers(),
          body: init?.body,
        });
        if (input.includes("todos.count")) {
          return new Response(
            JSON.stringify({
              type: "ok",
              unchanged: true,
              fresh: { tags: ["AppTag/Todos"], etag: "e1" },
            }),
            { headers: { "content-type": "application/json" } },
          );
        }
        return new Response(
          JSON.stringify({
            type: "ok",
            data: null,
            change: { tags: ["AppTag/Todos"], evict: [] },
          }),
          { headers: { "content-type": "application/json" } },
        );
      },
    });

    const qRes = await transport.queryFresh!(["todos", "count"], null, {
      etag: "e1",
    });
    expect(qRes.unchanged).toBe(true);
    expect(seen[0]?.headers.get("x-rspc-etag")).toBe("e1");
    expect(seen[0]?.headers.get("if-none-match")).toBeNull();

    // Plain `transport.query()` MUST reject unexpected `unchanged: true` envelopes.
    await expect(transport.query(["todos", "count"], null)).rejects.toBeInstanceOf(
      RspcTransportError,
    );

    await transport.mutation(["todos", "create"], null, {
      refresh: [
        {
          path: ["todos", "list"],
          input: { cursor: null },
          pages: 3,
          etags: ["p0", "p1", "p2"],
          tags: ["AppTag/Todos"],
        },
      ],
    });
    const body = JSON.parse(seen[2].body!);
    expect(body.refresh[0]).toEqual({
      path: ["todos", "list"],
      input: { cursor: null },
      pages: 3,
      etags: ["p0", "p1", "p2"],
      tags: ["AppTag/Todos"],
    });

    // Eviction MUST dominate freshness write tags in mutationResult!
    const evictEnv = decodeEnvelope(
      {
        type: "ok",
        data: null,
        change: { scope: "s1", from: "e1:0", rev: "e1:1", tags: ["Notice"], evict: ["Notice"] },
        refreshed: [
          { index: 0, data: "should-be-dropped", fresh: { etag: "n1", tags: ["Notice"] } },
        ],
      },
      200,
      false,
    );
    if (evictEnv instanceof Error) throw evictEnv;
    const evictRes = mutationResult(evictEnv, [
      { path: ["notice", "get"], input: null, tags: ["Notice"], slots: [0] },
    ]);
    expect(evictRes.refreshed).toEqual([]);
  });

  it("parses and normalizes in-router change_feed() ready/change/resync payloads and streams them over standard resumable SSE [FRESH-08][FRESH-09][FRESH-10]", async () => {
    expect(parseChangeFeedEvent({ type: "ready", scope: "org:1", rev: "e1:1" })).toEqual({
      type: "ready",
      scope: "org:1",
      rev: "e1:1",
    });
    expect(parseChangeFeedEvent({ type: "resync", scope: "org:1", rev: "e2:0" })).toEqual({
      type: "resync",
      scope: "org:1",
      rev: "e2:0",
    });
    expect(
      parseChangeFeedEvent({
        type: "change",
        event: { scope: "org:1", from: "e1:1", rev: "e1:2", tags: ["Todo"] },
      }),
    ).toEqual({
      type: "change",
      event: { scope: "org:1", from: "e1:1", rev: "e1:2", tags: ["Todo"], evict: [] },
    });
    // Rejects malformed payloads and empty change events without tags or evict.
    expect(parseChangeFeedEvent(null)).toBeUndefined();
    expect(parseChangeFeedEvent({ type: "unknown" })).toBeUndefined();
    expect(parseChangeFeedEvent({ type: "ready", scope: 42, rev: "e1:1" })).toBeUndefined();
    expect(parseChangeFeedEvent({ type: "change", event: { rev: "e1:2" } })).toBeUndefined();

    type FeedRoutes = {
      changes: {
        kind: "subscription";
        input: null;
        output: ChangeFeedEvent;
        error: never;
        resumable: true;
      };
    };

    const seenLastIds: (string | null)[] = [];
    const received: ChangeFeedEvent[] = [];
    const seenIds: string[] = [];
    const encoder = new TextEncoder();

    const client = createClient<FeedRoutes>({
      transport: httpTransport({
        url: "http://example.test/rpc",
        subscriptions: subscriptions(),
        fetch: async (_url, init) => {
          seenLastIds.push(init?.headers?.get("last-event-id") ?? null);
          const stream = new ReadableStream({
            start(controller) {
              controller.enqueue(
                encoder.encode(
                  'id: e1:1\ndata: {"type":"ok","data":{"type":"ready","scope":"org:1","rev":"e1:1"}}\n\n' +
                    'id: e1:2\ndata: {"type":"ok","data":{"type":"change","event":{"scope":"org:1","from":"e1:1","rev":"e1:2","tags":["Todo"]}}}\n\n' +
                    'data: {"type":"done"}\n\n',
                ),
              );
              controller.close();
            },
          });
          return new Response(stream, {
            status: 200,
            headers: { "content-type": "text/event-stream" },
          });
        },
      }),
    });

    await new Promise<void>((resolve, reject) => {
      client.changes.subscribe(null, {
        lastEventId: "e1:0",
        onData(raw) {
          const parsed = parseChangeFeedEvent(raw);
          if (parsed) received.push(parsed);
        },
        onEventId: (id) => seenIds.push(id),
        onError: reject,
        onComplete: resolve,
      });
    });

    expect(seenLastIds).toEqual(["e1:0"]);
    expect(seenIds).toEqual(["e1:1", "e1:2"]);
    expect(received).toEqual([
      { type: "ready", scope: "org:1", rev: "e1:1" },
      {
        type: "change",
        event: {
          scope: "org:1",
          from: "e1:1",
          rev: "e1:2",
          tags: ["Todo"],
          evict: [],
        },
      },
    ]);
  });

  it("parses optional committed change on error, middleware_error, and failure envelopes and preserves it through decodeError", () => {
    const rawChange = {
      scope: "org:1",
      from: "ep:0",
      rev: "ep:1",
      tags: ["Todo/1"],
      evict: ["Secret"],
    };
    const domain = decodeEnvelope(
      { type: "error", error: { code: "post_commit" }, change: rawChange },
      422,
      false,
    );
    expect(domain).toBeInstanceOf(RspcDomainError);
    if (!(domain instanceof RspcDomainError)) throw new Error("expected domain error");
    expect(domain.change).toEqual(rawChange);

    const decodedDomain = decodeError({ error: { decode: (wire) => ({ decoded: wire }) } }, domain);
    expect(decodedDomain).toBeInstanceOf(RspcDomainError);
    expect(decodedDomain.change).toEqual(rawChange);

    const brokenDecode = decodeError(
      {
        error: {
          decode() {
            throw new Error("codec boom");
          },
        },
      },
      domain,
    );
    expect(brokenDecode).toBeInstanceOf(RspcTransportError);
    expect(brokenDecode.change).toEqual(rawChange);

    const mw = decodeEnvelope(
      { type: "middleware_error", error: "blocked", change: rawChange },
      403,
      false,
    );
    expect(mw).toBeInstanceOf(RspcMiddlewareError);
    if (!(mw instanceof RspcMiddlewareError)) throw new Error("expected middleware error");
    expect(mw.change).toEqual(rawChange);

    const failure = decodeEnvelope(
      { type: "failure", code: "Internal", message: "response limit exceeded", change: rawChange },
      500,
      false,
    );
    expect(failure).toBeInstanceOf(RspcFrameworkError);
    if (!(failure instanceof RspcFrameworkError)) throw new Error("expected framework error");
    expect(failure.change).toEqual(rawChange);
  });

  it("allows unary-only createClient on routers with subscriptions, gates subscribe/iterate at compile & runtime, and propagates withContext into change_feed()", async () => {
    const unary = httpTransport({ url: "http://example.test/rpc" });
    expect("subscription" in unary).toBe(false);

    // Unary-only client on a router containing subscriptions compiles cleanly without subscriptions().
    type SubRoutes = {
      ping: { kind: "subscription"; input: null; output: string; error: never };
      changes: {
        kind: "subscription";
        input: null;
        output: ChangeFeedEvent;
        error: never;
        resumable: true;
        context: { auth: ReturnType<typeof contextHeader<"auth">> };
      };
      get: {
        kind: "query";
        input: null;
        output: string;
        error: never;
        context: { auth: ReturnType<typeof contextHeader<"auth">> };
      };
    };

    const unaryClient = createClient<SubRoutes>({
      transport: unary,
      contextHeaders: { auth: "authorization" },
      procedureContext: [
        [["get"], [["auth", true]]],
        [["changes"], [["auth", true]]],
      ],
    });
    expect(clientRuntime(unaryClient).hasSubscriptions).toBe(false);
    expect(clientRuntime(unaryClient).hasDynamicHeaders).toBe(false);
    const scopedUnary = withContext(unaryClient, { auth: contextHeader("auth", "alice") });
    // Calling .subscribe() or .iterate() on a unary-only client is a compile-time AND runtime error.
    expect(() =>
      // @ts-expect-error unary transport lacks subscriptions capability
      unaryClient.ping.subscribe(null, { onError() {} }),
    ).toThrow(RspcTransportError);
    expect(() =>
      // @ts-expect-error unary transport lacks subscriptions capability
      unaryClient.ping.subscribe(null),
    ).toThrow(/@rspc\/client\/sse/);
    expect(() =>
      // @ts-expect-error unary transport lacks subscriptions capability
      unaryClient.ping.iterate(null),
    ).toThrow(/@rspc\/client\/sse/);
    expect(() =>
      // @ts-expect-error withContext preserves unary-only subscription restriction
      scopedUnary.ping.subscribe(null),
    ).toThrow(/@rspc\/client\/sse/);

    // Bound `withContext` headers override static headers on in-router `change_feed()` subscriptions.
    const seenAuth: (string | null)[] = [];
    const encoder = new TextEncoder();

    const subTransport = httpTransport({
      url: "http://example.test/rpc",
      headers: () => ({ Authorization: "Bearer SMUGGLED_SHOULD_BE_STRIPPED" }),
      subscriptions: subscriptions(),
      fetch: async (_url, init) => {
        seenAuth.push(init?.headers?.get("authorization") ?? null);
        const stream = new ReadableStream({
          start(controller) {
            controller.enqueue(
              encoder.encode(
                'id: e1:1\ndata: {"type":"ok","data":{"type":"ready","scope":"t1","rev":"e1:1"}}\n\n' +
                  'data: {"type":"done"}\n\n',
              ),
            );
            controller.close();
          },
        });
        return new Response(stream, {
          status: 200,
          headers: { "content-type": "text/event-stream" },
        });
      },
    });

    const root = createClient<SubRoutes>({
      transport: subTransport,
      contractHash: "v1-0123456789abcdef01234567",
      contextHeaders: { auth: "authorization" },
      procedureContext: [
        [["get"], [["auth", true]]],
        [["changes"], [["auth", true]]],
      ],
    });
    expect(clientRuntime(root).contractHash).toBe("v1-0123456789abcdef01234567");
    expect(clientRuntime(root).hasSubscriptions).toBe(true);
    expect(clientRuntime(root).hasDynamicHeaders).toBe(true);

    const scoped = withContext(root, {
      auth: contextHeader("auth", {
        id: "alice",
        value: async () => "Bearer tok-1",
      }),
    });

    let readyRev = "";
    await new Promise<void>((resolve, reject) => {
      scoped.changes.subscribe(null, {
        onData(ev) {
          if (ev.type === "ready") readyRev = ev.rev;
        },
        onError: reject,
        onComplete: resolve,
      });
    });

    expect(seenAuth).toEqual(["Bearer tok-1"]);
    expect(readyRev).toBe("e1:1");
  });
});
