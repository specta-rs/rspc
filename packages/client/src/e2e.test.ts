import { describe, expect, it, vi } from "vitest";

import {
  type AppError,
  type AuthError,
  type ContextE2eProcedures,
  type E2eProcedures,
  e2eContextHeaders,
  setupE2eServer,
} from "../test/e2e-server";
import {
  type Client,
  contextHeader,
  createClient,
  httpTransport,
  isRspcError,
  RspcError,
  RspcFrameworkError,
  RspcMiddlewareError,
  u64,
} from "./index";
import { subscriptions } from "./sse";

const server = setupE2eServer();

async function expectStreamDropped(client: Client<E2eProcedures>, beforeDrops: number) {
  const deadline = Date.now() + 2_000;
  let afterDrops = beforeDrops;
  while (Date.now() < deadline) {
    afterDrops = await client.events.droppedCount.query();
    if (afterDrops >= beforeDrops + 1) break;
    await new Promise((r) => setTimeout(r, 40));
  }
  expect(afterDrops).toBe(beforeDrops + 1);
}

describe("E2E: @rspc/client against real rspc-axum server", () => {
  it("round trips canonical wide IDs through Serde, change tags and optional reads", async () => {
    type Id<K> = { kind: K; input: string; output: string; error: never };
    type Routes = { wide: { get: Id<"query">; write: Id<"mutation"> } };
    const transport = httpTransport({ url: server.url });
    const id = { input: u64, output: u64 };
    const codecs = { wide: { get: id, write: id } };
    const { wide } = createClient<Routes, typeof codecs>({
      transport,
      codecs,
    });
    for (const value of [0n, 9007199254740993n, 18446744073709551615n]) {
      expect(await wide.get.query(value)).toBe(value);
      expect(await wide.write.execute(value, { refresh: [wide.get.at(value)] })).toEqual({
        data: value,
        change: { tags: ["E2eTag/Wide"], evict: [] },
        refreshed: [value],
      });
    }
    for (const invalid of [1, "", "00", "+1", "-1", " 1", "1.0", "1e2", "18446744073709551616"]) {
      // @ts-expect-error exercise non-string values from an untrusted response
      expect(() => u64.decode(invalid)).toThrow();
      await expect(transport.query(["wide", "get"], invalid)).rejects.toMatchObject({
        code: "BadInput",
      });
    }
  });

  it("delivers mutation change tags once and discards queued deps on failure", async () => {
    const client = createClient<E2eProcedures>({
      transport: httpTransport({ url: server.url, subscriptions: subscriptions() }),
    });
    const create = (name: string) => client.users.create.execute({ name }, {});
    const result = await create("Ada");
    expect(result.data).toEqual({ id: 7, name: "Ada" });
    expect(result.refreshed).toEqual([]);
    await expect(create("")).rejects.toMatchObject({ kind: "domain" });
    expect(result.change?.evict).toEqual([]);
    expect((result.change?.tags ?? []).toSorted()).toEqual(["E2eTag/User/7", "E2eTag/UsersList"]);
  });

  it("distinguishes HTTP admission from middleware with the same status", async () => {
    const client = createClient<ContextE2eProcedures>({
      contextHeaders: e2eContextHeaders,
      transport: httpTransport({ url: server.url, subscriptions: subscriptions() }),
    });
    const update = (value: string) =>
      client.ctx.update.outcome(
        { name: "Ada" },
        {
          context: {
            auth: contextHeader("auth", { id: "alice", value: () => value }),
          },
        },
      );
    await expect(update("invalid")).resolves.toMatchObject({
      write: "rejected",
      failure: { kind: "framework", code: "ContextHeader", status: 401 },
    });
    await expect(update("Bearer expired")).resolves.toMatchObject({
      write: "unknown",
      failure: { kind: "middleware", error: { code: "Expired" }, status: 401 },
    });
    await expect(update("Bearer alice")).resolves.toMatchObject({
      write: "acknowledged",
      result: { data: "alice:Ada" },
    });
  });

  it("executes GET/POST queries, percent-encoded keys, async headers, and mutations", async () => {
    const client = createClient<E2eProcedures>({
      transport: httpTransport({
        url: server.url,
        headers: async () => ({ Authorization: "Bearer secret-jwt" }),
        subscriptions: subscriptions(),
      }),
    });

    expect(await client.whoami.query()).toBe("Bearer secret-jwt");
    expect(await client["space key"].query()).toBe("spaced-ok");
    expect(await client.users.get.query(42)).toEqual({
      id: 42,
      name: "user-42",
    });
    expect(await client.users.get.query(7, { method: "POST" })).toEqual({
      id: 7,
      name: "user-7",
    });
    expect(await client.users.create.mutate({ name: "Ada" })).toEqual({
      id: 7,
      name: "Ada",
    });
  });

  it("surfaces domain errors (422), 404 NotFound, 400 BadInput, and 500 Internal without leaks", async () => {
    const client = createClient<E2eProcedures>({
      transport: httpTransport({ url: server.url, subscriptions: subscriptions() }),
    });

    // 422 domain error
    try {
      await client.users.create.mutate({ name: "" });
      expect.unreachable("should throw domain error");
    } catch (err) {
      expect(err).toBeInstanceOf(RspcError);
      if (isRspcError<AppError>(err) && err.kind === "domain") {
        expect(err.status).toBe(422);
        expect(err.error).toEqual({ code: "EmptyName" });
      } else {
        expect.unreachable("expected domain error");
      }
    }

    // 404 NotFound
    try {
      await client.missing.query();
      expect.unreachable("should throw NotFound");
    } catch (err) {
      if (err instanceof RspcError && err.kind === "framework") {
        expect(err.status).toBe(404);
        expect(err.code).toBe("NotFound");
      } else {
        expect.unreachable("expected framework error");
      }
    }

    // 400 BadInput (runtime wrong type)
    try {
      await (client.users.get.query as any)("not-a-number");
      expect.unreachable("should throw BadInput");
    } catch (err) {
      if (err instanceof RspcError && err.kind === "framework") {
        expect(err.status).toBe(400);
        expect(err.code).toBe("BadInput");
      } else {
        expect.unreachable("expected framework error");
      }
    }

    // 500 Internal (panic never leaks)
    try {
      await client.panic.query();
      expect.unreachable("should throw Internal");
    } catch (err) {
      if (err instanceof RspcError && err.kind === "framework") {
        expect(err.status).toBe(500);
        expect(err.code).toBe("Internal");
        expect(err.message).not.toContain("SECRET_UNARY_PANIC");
      } else {
        expect.unreachable("expected framework error");
      }
    }
  });

  it("rejects immediately without hanging when a unary query hits a subscription endpoint (B2 / CLIENT-03)", async () => {
    const client = createClient<E2eProcedures>({
      transport: httpTransport({ url: server.url, subscriptions: subscriptions() }),
    });

    const beforeDrops = await client.events.droppedCount.query();
    try {
      await (client.events.idle as any).query();
      expect.unreachable("unary call to subscription must reject");
    } catch (err) {
      expect(err instanceof RspcError && err.kind === "transport").toBe(true);
      if (err instanceof RspcError && err.kind === "transport") {
        expect(err.status).toBe(200);
      }
    }

    await expectStreamDropped(client, beforeDrops);
  });

  it("streams SSE subscriptions over GET and POST, handles terminal errors/panics, and drops idle stream on unsubscribe", async () => {
    const client = createClient<E2eProcedures>({
      transport: httpTransport({ url: server.url, subscriptions: subscriptions() }),
    });

    // GET subscription
    const getItems: number[] = [];
    await new Promise<void>((resolve, reject) => {
      client.events.ticks.subscribe(3, {
        onData: (n) => getItems.push(n),
        onComplete: () => resolve(),
        onError: (e) => reject(e),
      });
    });
    expect(getItems).toEqual([0, 1, 2]);

    // POST subscription
    const postItems: number[] = [];
    await new Promise<void>((resolve, reject) => {
      client.events.ticks.subscribe(2, {
        method: "POST",
        onData: (n) => postItems.push(n),
        onComplete: () => resolve(),
        onError: (e) => reject(e),
      });
    });
    expect(postItems).toEqual([0, 1]);

    // Pre-stream 400 BadInput on subscription (RES-03 / CLIENT-03)
    const badInputErr = await new Promise<unknown>((resolve) => {
      (client.events.ticks.subscribe as any)("bad", {
        onError: (e: unknown) => resolve(e),
      });
    });
    expect(badInputErr instanceof RspcError && badInputErr.kind === "framework").toBe(true);
    if (badInputErr instanceof RspcError && badInputErr.kind === "framework") {
      expect(badInputErr.status).toBe(400);
      expect(badInputErr.code).toBe("BadInput");
    }

    // Mid-stream domain error (SSE-05)
    const errItems: number[] = [];
    const midErr = await new Promise<unknown>((resolve) => {
      client.events.error.subscribe(undefined, {
        onData: (n) => errItems.push(n),
        onError: (e) => resolve(e),
        onComplete: () => resolve("unexpected-complete"),
      });
    });
    expect(errItems).toEqual([1]);
    expect(isRspcError<AppError>(midErr) && midErr.kind === "domain").toBe(true);
    if (isRspcError<AppError>(midErr) && midErr.kind === "domain") {
      expect(midErr.error).toEqual({
        code: "MidStream",
        detail: { reason: "boom" },
      });
    }

    // Mid-stream panic (SSE-06)
    const panicItems: number[] = [];
    const panicErr = await new Promise<unknown>((resolve) => {
      client.events.panic.subscribe(undefined, {
        onData: (n) => panicItems.push(n),
        onError: (e) => resolve(e),
        onComplete: () => resolve("unexpected-complete"),
      });
    });
    expect(panicItems).toEqual([42]);
    expect(panicErr instanceof RspcError && panicErr.kind === "framework").toBe(true);
    if (panicErr instanceof RspcError && panicErr.kind === "framework") {
      expect(panicErr.code).toBe("Internal");
      expect(panicErr.message).not.toContain("SECRET_E2E_PANIC");
    }

    // Unsubscribe cancels TCP stream and drops Rust IdleDropStream (CANCEL-01 / CANCEL-02)
    const beforeDrops = await client.events.droppedCount.query();
    await new Promise<void>((resolve, reject) => {
      const sub = client.events.idle.subscribe(undefined, {
        onStarted: () => {
          sub.unsubscribe();
          resolve();
        },
        onError: (e) => reject(e),
      });
    });

    await expectStreamDropped(client, beforeDrops);
  });

  it("executes ContextHeader queries, mutations, SSE subscriptions, ContextHeader failures, and RspcMiddlewareError against real Rust server", async () => {
    const client = createClient<ContextE2eProcedures>({
      contextHeaders: e2eContextHeaders,
      transport: httpTransport({
        url: server.url,
        // Verify static headers matching contextHeaders are stripped before sending!
        headers: { Authorization: "Bearer SMUGGLED_SHOULD_BE_STRIPPED" },
        subscriptions: subscriptions(),
      }),
    });

    const alice = contextHeader("auth", {
      id: "user_alice",
      value: async () => "Bearer alice",
    });
    const acme = contextHeader("tenant", "org_acme");

    expect(
      await client.ctx.profile.query(null, {
        context: { auth: alice, tenant: acme },
      }),
    ).toBe("alice@org_acme");

    expect(
      await client.ctx.profile.query(null, {
        context: { auth: alice, tenant: null },
      }),
    ).toBe("alice@default");

    expect(await client.ctx.update.mutate({ name: "hello" }, { context: { auth: alice } })).toBe(
      "alice:hello",
    );

    // Invalid optional tenant header -> server 400 ContextHeader failure
    try {
      await client.ctx.profile.query(null, {
        context: {
          auth: alice,
          tenant: contextHeader("tenant", "bad_prefix"),
        },
      });
      expect.unreachable("bad tenant should fail with ContextHeader");
    } catch (err) {
      expect(err).toBeInstanceOf(RspcFrameworkError);
      if (err instanceof RspcFrameworkError) {
        expect(err.code).toBe("ContextHeader");
        expect(err.status).toBe(400);
      }
    }

    // Middleware error with 403 status -> RspcMiddlewareError
    try {
      await client.ctx.profile.query(null, {
        context: {
          auth: contextHeader("auth", {
            id: "u_forbid",
            value: async () => "Bearer forbidden",
          }),
          tenant: null,
        },
      });
      expect.unreachable("forbidden token should fail with middleware error");
    } catch (err) {
      expect(err).toBeInstanceOf(RspcMiddlewareError);
      if (isRspcError<AppError, AuthError>(err) && err.kind === "middleware") {
        expect(err.status).toBe(403);
        expect(err.error).toEqual({ code: "Forbidden" });
      } else {
        expect.unreachable("expected middleware error");
      }
    }

    // Only accepted subscriptions report that streaming started.
    const items: string[] = [];
    await new Promise<void>((resolve, reject) => {
      client.ctx.stream.subscribe(2, {
        context: { auth: alice },
        onData: (v) => items.push(v),
        onComplete: () => resolve(),
        onError: (e) => reject(e),
      });
    });
    expect(items).toEqual(["alice-0", "alice-1"]);
    expect(
      await Array.fromAsync(client.ctx.stream.iterate(2, { context: { auth: alice } })),
    ).toEqual(items);

    const sseMwErr = await new Promise<unknown>((resolve, reject) => {
      client.ctx.stream.subscribe(2, {
        context: {
          auth: contextHeader("auth", {
            id: "u_exp",
            value: async () => "Bearer expired",
          }),
        },
        onStarted: () => reject(new Error("expired token opened SSE")),
        onError: resolve,
      });
    });
    expect(sseMwErr).toBeInstanceOf(RspcMiddlewareError);
    expect(sseMwErr).toMatchObject({
      kind: "middleware",
      status: 401,
      error: { code: "Expired" },
    });
  });

  it("streams resumable SSE subscriptions over GET/POST with Last-Event-ID replay, untracked items, and 422 CursorExpired", async () => {
    const client = createClient<E2eProcedures>({
      transport: httpTransport({ url: server.url, subscriptions: subscriptions() }),
    });
    type Options = Parameters<typeof client.events.resumable.subscribe>[1];
    /** Collect the stream until `done`. Rejects with the terminal error. */
    const collect = (opts: Options = {}) =>
      new Promise<{ data: string[]; ids: string[] }>((resolve, reject) => {
        const data: string[] = [];
        const ids: string[] = [];
        client.events.resumable.subscribe(3, {
          ...opts,
          onData: (v) => data.push(v),
          onEventId: (id) => ids.push(id),
          onComplete: () => resolve({ data, ids }),
          onError: reject,
        });
      });

    // A fresh GET stream yields the tracked items plus the untracked ephemeral item.
    expect(await collect()).toEqual({
      data: ["ev-1", "ephemeral", "ev-2", "ev-3"],
      ids: ["1", "2", "3"],
    });
    // Resuming over POST from cursor "1" replays only ev-2 and ev-3.
    expect(await collect({ method: "POST", lastEventId: "1" })).toEqual({
      data: ["ev-2", "ev-3"],
      ids: ["2", "3"],
    });

    // An expired cursor returns a 422 domain error before SSE opens (onStarted never fires).
    const onStarted = vi.fn();
    const expiredErr = await collect({ lastEventId: "expired", onStarted }).catch((e) => e);
    expect(isRspcError<AppError>(expiredErr)).toBe(true);
    expect(expiredErr).toMatchObject({
      kind: "domain",
      status: 422,
      error: { code: "CursorExpired" },
    });
    expect(onStarted).not.toHaveBeenCalled();

    // Sending Last-Event-ID to a non-resumable subscription is rejected by server with 400 BadInput.
    const rawResp = await fetch(`${server.url}/events.ticks?input=2`, {
      headers: { "Last-Event-ID": "1" },
    });
    expect(rawResp.status).toBe(400);
    expect(await rawResp.json()).toMatchObject({ type: "failure", code: "BadInput" });
  });
});
