import { describe, expect, it } from "vitest";

import { decodeError } from "./codec";
import {
  decodeEnvelope,
  httpTransport,
  mutationResult,
  parseRevision,
  queryResult,
  RspcDomainError,
  RspcFrameworkError,
  RspcMiddlewareError,
  RspcTransportError,
  tagsHit,
} from "./index";
import { tagMatches } from "./protocol";
import { changeFeed, connectChangeFeed } from "./sse";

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

  it("connectChangeFeed parses ready/change/resync, reconnects with Last-Event-ID, and stops by default on 4xx (except 408/429) [FRESH-08][FRESH-09][FRESH-10]", async () => {
    let calls = 0;
    const received: unknown[] = [];
    const errors: unknown[] = [];
    const seenLastIds: (string | null)[] = [];
    const encoder = new TextEncoder();

    const sub = connectChangeFeed({
      url: "http://example.test/rpc",
      reconnect: (_attempt, err) => {
        if (err instanceof RspcTransportError && err.status === 404) return false;
        return 5;
      },
      onError: (err) => errors.push(err),
      fetch: async (_url, init) => {
        calls++;
        seenLastIds.push(init?.headers?.get("last-event-id") ?? null);
        if (calls === 1) {
          const stream = new ReadableStream({
            start(controller) {
              controller.enqueue(
                encoder.encode(
                  'event: ready\nid: e1:1\ndata: {"scope":"org:1","rev":"e1:1"}\n\n' +
                    'event: change\nid: e1:2\ndata: {"scope":"org:1","from":"e1:1","rev":"e1:2","tags":["Todo"]}\n\n',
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
        return new Response("not found", {
          status: 404,
          headers: { "content-type": "text/plain" },
        });
      },
      onEvent(ev) {
        received.push(ev);
      },
    });

    await new Promise((r) => setTimeout(r, 40));
    sub.unsubscribe();

    expect(calls).toBe(2);
    expect(seenLastIds).toEqual([null, "e1:2"]);
    expect(errors.length).toBe(1);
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

  it("connectChangeFeed evaluates dynamic after() thunk on reconnect, stops on default 4xx, and allows custom reconnect to override 401/403 [FRESH-08][FRESH-09]", async () => {
    let calls = 0;
    const seenUrls: string[] = [];
    const seenLastIds: (string | null)[] = [];
    const errors: number[] = [];
    const encoder = new TextEncoder();

    const sub = connectChangeFeed({
      url: "http://example.test/rpc",
      after: () => (calls === 0 ? "e1:0" : "e1:1"),
      // Custom reconnect overrides default 4xx stop on first 401 (e.g. token refresh), then stops on second.
      reconnect: (attempt, err) => {
        if (!err) return 5;
        if (err instanceof RspcTransportError && err.status === 401 && attempt <= 1) return 5;
        return false;
      },
      onError: (err) => errors.push(err.status ?? 0),
      fetch: async (url, init) => {
        calls++;
        seenUrls.push(url);
        seenLastIds.push(init?.headers?.get("last-event-id") ?? null);
        if (calls === 1) {
          const stream = new ReadableStream({
            start(controller) {
              controller.enqueue(
                encoder.encode(
                  'event: change\nid: e1:5\ndata: {"scope":"org:1","from":"e1:4","rev":"e1:5","tags":["Todo"]}\n\n',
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
        return new Response("unauthorized", {
          status: 401,
          headers: { "content-type": "text/plain" },
        });
      },
      onEvent() {},
    });

    await new Promise((r) => setTimeout(r, 50));
    sub.unsubscribe();

    // Attempt 1: stream ends -> attempt 2 gets 401 (custom reconnect allows 1 retry) -> attempt 3 gets 401 and stops.
    expect(calls).toBe(3);
    expect(seenUrls[0]).toContain("after=e1%3A0");
    expect(seenUrls[1]).toContain("after=e1%3A1");
    expect(seenLastIds).toEqual(["e1:0", "e1:1", "e1:1"]);
    expect(errors).toEqual([401, 401]);

    // Default reconnect (omitted) stops immediately on 403 without retrying.
    let defaultCalls = 0;
    const defaultSub = connectChangeFeed({
      url: "http://example.test/rpc",
      fetch: async () => {
        defaultCalls++;
        return new Response("forbidden", { status: 403 });
      },
      onEvent() {},
    });
    await new Promise((r) => setTimeout(r, 35));
    defaultSub.unsubscribe();
    expect(defaultCalls).toBe(1);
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

  it("allows unary-only createClient on routers with subscriptions, gates subscribe/iterate at compile & runtime, and propagates withContext into changeFeed", async () => {
    const unary = httpTransport({ url: "http://example.test/rpc" });
    expect("subscription" in unary).toBe(false);
    expect("changeFeed" in unary).toBe(false);

    // Unary-only client on a router containing subscriptions compiles cleanly without subscriptions().
    const { createClient, withContext, contextHeader, clientRuntime } = await import("./index");
    type SubRoutes = {
      ping: { kind: "subscription"; input: null; output: string; error: never };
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
      procedureContext: [[["get"], [["auth", true]]]],
    });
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

    // Bound `withContext` headers are resolved on changeFeed connect attempts, and 401 retries once.
    let tokenCalls = 0;
    const seenAuth: (string | null)[] = [];
    const seenAfter: (string | null)[] = [];
    const states: string[] = [];
    const encoder = new TextEncoder();

    const feedTransport = httpTransport({
      url: "http://example.test/rpc",
      headers: { Authorization: "Bearer SMUGGLED_SHOULD_BE_STRIPPED" },
      changeFeed: changeFeed(),
      fetch: async (_url, init) => {
        seenAuth.push(init?.headers?.get("authorization") ?? null);
        seenAfter.push(init?.headers?.get("last-event-id") ?? null);
        if (seenAuth.length === 1) {
          return new Response("expired", { status: 401 });
        }
        const stream = new ReadableStream({
          start(controller) {
            // Malformed frame with an id MUST NOT advance lastEventId!
            controller.enqueue(
              encoder.encode(
                "event: change\nid: bad:999\ndata: not-json\n\n" +
                  'event: ready\nid: e1:1\ndata: {"scope":"t1","rev":"e1:1"}\n\n',
              ),
            );
          },
        });
        return new Response(stream, {
          status: 200,
          headers: { "content-type": "text/event-stream" },
        });
      },
    });

    type QueryOnly = {
      get: SubRoutes["get"];
    };
    const root = createClient<QueryOnly>({
      transport: feedTransport,
      contractHash: "v1-0123456789abcdef01234567",
      contextHeaders: { auth: "authorization" },
      procedureContext: [[["get"], [["auth", true]]]],
    });
    expect(clientRuntime(root).contractHash).toBe("v1-0123456789abcdef01234567");

    const scoped = withContext(root, {
      auth: contextHeader("auth", {
        id: "alice",
        value: async () => `Bearer tok-${++tokenCalls}`,
      }),
    });

    let readyRev = "";
    const sub = clientRuntime(scoped).changeFeed!({
      // Authoritative dynamic after() returning undefined must NOT fall back to transport lastEventId.
      after: () => undefined,
      onState: (s) => states.push(s.type),
      onEvent(ev) {
        if (ev.type === "ready") readyRev = ev.rev;
      },
    });

    await new Promise((r) => setTimeout(r, 400));
    sub.unsubscribe();

    expect(seenAuth).toEqual(["Bearer tok-1", "Bearer tok-2"]);
    expect(seenAfter).toEqual([null, null]);
    expect(readyRev).toBe("e1:1");
    expect(states).toContain("connecting");
    expect(states).toContain("retrying");
  });
});
