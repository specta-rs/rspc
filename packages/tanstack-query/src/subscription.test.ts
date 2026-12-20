import {
  createClient,
  type FetchLike,
  httpTransport,
  type RspcError,
  RspcTransportError,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { skipToken } from "@tanstack/query-core";
import { afterEach, beforeEach, describe, expect, expectTypeOf, it, vi } from "vitest";

import { createTanstackQueryUtils } from "./index";
import { useSubscription } from "./react";
import {
  runSubscription,
  type SubscribableUtils,
  type SubscribeOptions,
  type SubscriptionState,
  stateForHash,
  subscriptionHash,
  UTILS_CLIENT,
} from "./subscription";
import type { inferError, inferInput, inferOutput } from "./types";

type AppError = { code: "Boom" };
type Route<Kind, Input, Output> = {
  kind: Kind;
  input: Input;
  output: Output;
  error: AppError;
};
type TestProcedures = {
  version: Route<"query", null, string>;
  users: { create: Route<"mutation", { name: string }, { id: number }> };
  ticks: Route<"subscription", number, number>;
};

/** SSE body sending `count` values, then an error frame (`fail`), nothing (`hold`) or `done`. */
function sseFetch(opts: { fail?: boolean; hold?: boolean } = {}) {
  const aborted: string[] = [];
  const fetch: FetchLike = async (url, init) => {
    const count = JSON.parse(new URL(url, "http://test").searchParams.get("input")!) as number;
    const enc = new TextEncoder();
    const body = new ReadableStream({
      start(controller) {
        for (let i = 0; i < count; i++) {
          controller.enqueue(enc.encode(`data: {"type":"ok","data":${i}}\n\n`));
        }
        if (opts.fail) {
          controller.enqueue(enc.encode('data: {"type":"error","error":{"code":"Boom"}}\n\n'));
        }
        if (!opts.fail && !opts.hold) {
          controller.enqueue(enc.encode('data: {"type":"done"}\n\n'));
        }
        init?.signal?.addEventListener("abort", () => {
          aborted.push(url);
          try {
            controller.close();
          } catch {}
        });
        if (!opts.hold) controller.close();
      },
    });
    return new Response(body, {
      status: 200,
      headers: { "Content-Type": "text/event-stream" },
    });
  };
  return { fetch, aborted };
}

function utilsFor(fetch: FetchLike) {
  return createTanstackQueryUtils(
    createClient<TestProcedures>({
      transport: httpTransport({
        url: "http://test/rspc",
        fetch,
        subscriptions: subscriptions(),
      }),
    }),
  );
}

function waitFor(check: () => boolean) {
  return new Promise<void>((resolve, reject) => {
    const started = Date.now();
    const tick = () => {
      if (check()) return resolve();
      if (Date.now() - started > 2000) return reject(new Error("timed out"));
      setTimeout(tick, 5);
    };
    tick();
  });
}

describe("subscription reconnect", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  const offline = new RspcTransportError("lost", { reconnectable: true });

  function open(options: SubscribeOptions = {}, completeImmediately = false) {
    const calls: SubscribeOptions[] = [];
    const states: SubscriptionState<unknown, unknown>[] = [];
    const unsubscribe = vi.fn();
    const stop = runSubscription(
      {
        subscribe(call) {
          calls.push(call);
          if (completeImmediately) call.onComplete!();
          return { unsubscribe };
        },
      },
      () => options,
      (state) => states.push(state),
    );
    return { calls, states, stop, unsubscribe, options };
  }

  it("only retries connection failures, unexpected EOF and Unavailable by default", async () => {
    const stream = (body: BodyInit) =>
      new Response(body, {
        headers: { "content-type": "text/event-stream" },
      });
    const frame = (value: unknown) => async () => stream(`data: ${JSON.stringify(value)}\n\n`);
    const failure = (code: string) => frame({ type: "failure", code, message: "failed" });
    const reject = (error: Error) => async () => {
      throw error;
    };
    const reset = async () =>
      stream(
        new ReadableStream({
          start(c) {
            c.error(new Error("reset"));
          },
        }),
      );
    const denied = { type: "middleware_error", error: "denied" };
    const auth = async () => new Response(JSON.stringify(denied), { status: 401 });
    const invalid = async () => new Response("<html>error</html>", { status: 503 });
    const abort = new DOMException("cancelled", "AbortError");
    const cases: [string, FetchLike, boolean][] = [
      ["network", reject(new TypeError("offline")), true],
      ["read", reset, true],
      ["truncated", async () => stream(": keepalive\n\n"), true],
      ["shutdown", failure("Unavailable"), true],
      ["complete", frame({ type: "done" }), false],
      ["malformed", async () => stream("data: bad json\n\n"), false],
      ["domain", frame({ type: "error", error: "gone" }), false],
      ["middleware", frame(denied), false],
      ["internal", failure("Internal"), false],
      ["auth", auth, false],
      ["invalid response", invalid, false],
      ["abort", reject(abort), false],
    ];
    for (const [name, response, retry] of cases) {
      const fetch = vi.fn(response);
      const ended = vi.fn();
      const stop = runSubscription(
        utilsFor(fetch).ticks as unknown as SubscribableUtils,
        () => ({ input: 1, onError: ended, onComplete: ended }),
        () => {},
      );
      await vi.advanceTimersByTimeAsync(999);
      expect(ended, name).toHaveBeenCalledTimes(1);
      expect(fetch, name).toHaveBeenCalledTimes(1);
      await vi.advanceTimersByTimeAsync(201);
      expect(fetch, name).toHaveBeenCalledTimes(retry ? 2 : 1);
      stop();
    }
  });

  it("jitters exponential backoff up to 30 seconds, resists 1-item flapping storms, resets only after 30s healthy uptime, and honors opt-out", () => {
    const random = vi.spyOn(Math, "random").mockReturnValue(0.5);
    const { calls, options, stop } = open();
    for (const delay of [1100, 2200, 4400, 8800, 17600, 27500, 27500]) {
      const count = calls.length;
      calls.at(-1)!.onStarted!();
      // Even emitting 1 item right before dropping must NOT reset backoff (prevents flapping storm).
      calls.at(-1)!.onData!(count);
      calls.at(-1)!.onError!(offline);
      vi.advanceTimersByTime(delay - 1);
      expect(calls).toHaveLength(count);
      vi.advanceTimersByTime(1);
      expect(calls).toHaveLength(count + 1);
    }
    random.mockReturnValue(0);
    // Staying healthy for >= 30s resets backoff to attempt 0 (1000ms base delay).
    calls.at(-1)!.onData!(5);
    vi.advanceTimersByTime(30_000);
    calls.at(-1)!.onError!(offline);
    vi.advanceTimersByTime(999);
    expect(calls).toHaveLength(8);
    vi.advanceTimersByTime(1);
    expect(calls).toHaveLength(9);
    calls.at(-1)!.onError!(offline);
    options.reconnect = false;
    vi.advanceTimersByTime(30000);
    expect(calls).toHaveLength(9);
    stop();
    const disabled = open({ reconnect: false });
    disabled.calls[0].onError!(offline);
    vi.advanceTimersByTime(30000);
    expect(disabled.calls).toHaveLength(1);
    disabled.stop();
  });

  it("reopens with fresh options, resets backoff after 30s healthy uptime, and cancels pending retries", () => {
    const reconnect = vi.fn(() => 10);
    const { calls, states, options, stop } = open({ reconnect });
    calls[0].onError!(offline);
    options.headers = { version: 1 };
    vi.advanceTimersByTime(9);
    expect(calls).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(calls[1].headers).toEqual({ version: 1 });
    expect(states.at(-1)).toMatchObject({
      status: "connecting",
      error: undefined,
    });
    calls[1].onStarted!();
    calls[1].onError!(offline);
    vi.advanceTimersByTime(10);
    calls[2].onData!(42);
    calls[0].onData!(1);
    // Stay healthy for 30s so attempt resets to 0 before completion.
    vi.advanceTimersByTime(30_000);
    calls[2].onComplete!();
    expect(states.at(-1)).toMatchObject({ status: "complete", data: 42 });
    expect(reconnect.mock.calls).toEqual([
      [0, offline],
      [1, offline],
      [0, null],
    ]);
    stop();
    vi.advanceTimersByTime(100);
    expect(calls).toHaveLength(3);
  });

  it("stops when the policy declines a retry or is removed during backoff", () => {
    const removed = open({ reconnect: () => 10 }, true);
    delete removed.options.reconnect;
    const declined = open({ reconnect: () => false }, true);
    vi.advanceTimersByTime(10);
    expect(removed.calls).toHaveLength(1);
    expect(declined.calls).toHaveLength(1);
    removed.stop();
    declined.stop();
  });

  it("closes a retry disposed from a synchronous callback", () => {
    let count = 0;
    const { stop, unsubscribe } = open(
      {
        reconnect: () => 1,
        onComplete() {
          if (++count === 2) stop();
        },
      },
      true,
    );
    vi.advanceTimersByTime(10);
    expect(count).toBe(2);
    expect(unsubscribe).toHaveBeenCalledTimes(2);
    expect(vi.getTimerCount()).toBe(0);
  });
});

describe("runSubscription", () => {
  it("moves from connecting to active to complete and keeps the last value", async () => {
    const utils = utilsFor(sseFetch().fetch);
    const states: SubscriptionState<unknown, unknown>[] = [];
    const seen: unknown[] = [];
    runSubscription(
      utils.ticks as unknown as SubscribableUtils,
      () => ({ input: 3, onData: (v) => seen.push(v) }),
      (s) => states.push(s),
    );
    await waitFor(() => states.at(-1)?.status === "complete");
    expect(states[0]).toEqual({
      status: "connecting",
      data: undefined,
      error: undefined,
    });
    expect(states.at(-1)).toEqual({
      status: "complete",
      data: 2,
      error: undefined,
    });
    expect(seen).toEqual([0, 1, 2]);
  });

  it("reports stream errors and stops", async () => {
    const utils = utilsFor(sseFetch({ fail: true }).fetch);
    const states: SubscriptionState<unknown, unknown>[] = [];
    runSubscription(
      utils.ticks as unknown as SubscribableUtils,
      () => ({ input: 1 }),
      (s) => states.push(s),
    );
    await waitFor(() => states.at(-1)?.status === "error");
    const last = states.at(-1)!;
    expect(last.data).toBe(0);
    expect(last.error).toMatchObject({ error: { code: "Boom" } });
  });

  it("aborts the request when stopped and ignores later events", async () => {
    const { fetch, aborted } = sseFetch({ hold: true });
    const utils = utilsFor(fetch);
    const states: SubscriptionState<unknown, unknown>[] = [];
    const stop = runSubscription(
      utils.ticks as unknown as SubscribableUtils,
      () => ({ input: 1 }),
      (s) => states.push(s),
    );
    await waitFor(() => states.at(-1)?.data === 0);
    stop();
    await waitFor(() => aborted.length === 1);
    const count = states.length;
    await new Promise((r) => setTimeout(r, 20));
    expect(states.length).toBe(count);
  });

  it("reads the latest callbacks for each event", async () => {
    const utils = utilsFor(sseFetch().fetch);
    const first: unknown[] = [];
    const second: unknown[] = [];
    let opts = {
      input: 2,
      onData: (v: unknown) => {
        first.push(v);
        opts = { input: 2, onData: (w) => second.push(w) };
      },
    };
    let done = false;
    runSubscription(
      utils.ticks as unknown as SubscribableUtils,
      () => opts,
      (s) => {
        done = s.status === "complete";
      },
    );
    await waitFor(() => done);
    expect(first).toEqual([0]);
    expect(second).toEqual([1]);
  });

  it("ignores a signal so only the hook can close the stream", async () => {
    const utils = utilsFor(sseFetch().fetch);
    const states: SubscriptionState<unknown, unknown>[] = [];
    runSubscription(
      utils.ticks as unknown as SubscribableUtils,
      () => ({ input: 2, signal: AbortSignal.abort() }),
      (s) => states.push(s),
    );
    await waitFor(() => states.at(-1)?.status === "complete");
    expect(states.at(-1)?.data).toBe(1);
  });

  it("reports a throwing callback and keeps the stream open", async () => {
    const utils = utilsFor(sseFetch().fetch);
    const reported: unknown[] = [];
    const original = globalThis.reportError;
    globalThis.reportError = (err) => reported.push(err);
    try {
      const states: SubscriptionState<unknown, unknown>[] = [];
      const seen: unknown[] = [];
      runSubscription(
        utils.ticks as unknown as SubscribableUtils,
        () => ({
          input: 3,
          onData: (v) => {
            seen.push(v);
            if (v === 0) throw new Error("callback failed");
          },
        }),
        (s) => states.push(s),
      );
      await waitFor(() => states.at(-1)?.status === "complete");
      expect(seen).toEqual([0, 1, 2]);
      expect(states.at(-1)).toEqual({
        status: "complete",
        data: 2,
        error: undefined,
      });
      expect(reported).toEqual([new Error("callback failed")]);
    } finally {
      globalThis.reportError = original;
    }
  });
});

describe("utils client identity", () => {
  it("exposes the client behind every utils proxy", () => {
    const client = createClient<TestProcedures>({
      transport: httpTransport({ url: "http://test/rspc", subscriptions: subscriptions() }),
    });
    const utils = createTanstackQueryUtils(client);
    const proc = utils.ticks as unknown as SubscribableUtils;
    expect(proc[UTILS_CLIENT]).toBe(client);
    expect(
      (createTanstackQueryUtils(client).ticks as unknown as SubscribableUtils)[UTILS_CLIENT],
    ).toBe(client);
  });
});

describe("subscriptionHash", () => {
  it("is null for skipToken and follows the input", () => {
    const utils = utilsFor(sseFetch().fetch);
    const proc = utils.ticks as unknown as SubscribableUtils;
    expect(subscriptionHash(proc, skipToken)).toBeNull();
    expect(subscriptionHash(proc, { input: 1 })).toBe(
      subscriptionHash(proc, { input: 1, onData() {} }),
    );
    expect(subscriptionHash(proc, { input: 1 })).not.toBe(subscriptionHash(proc, { input: 2 }));
  });
});

describe("stateForHash", () => {
  const active: SubscriptionState<unknown, unknown> = {
    status: "active",
    data: 7,
    error: undefined,
  };
  const client = {};
  const connecting = {
    status: "connecting",
    data: undefined,
    error: undefined,
  };

  it("returns the stored state for the same subscription", () => {
    expect(stateForHash({ hash: "a", client, state: active }, "a", client)).toBe(active);
  });

  it("hides the previous stream's data when the input changes", () => {
    expect(stateForHash({ hash: "a", client, state: active }, "b", client)).toEqual(connecting);
  });

  it("hides the previous stream's data when the client changes", () => {
    expect(stateForHash({ hash: "a", client, state: active }, "a", {})).toEqual(connecting);
  });

  it("reports idle as soon as skipToken is passed", () => {
    expect(stateForHash({ hash: "a", client, state: active }, null, client)).toEqual({
      status: "idle",
      data: undefined,
      error: undefined,
    });
  });
});

describe("types", () => {
  it("infers input, output and error from procedure utils", () => {
    const utils = utilsFor(sseFetch().fetch);
    expectTypeOf<inferInput<typeof utils.users.create>>().toEqualTypeOf<{
      name: string;
    }>();
    expectTypeOf<inferOutput<typeof utils.version>>().toEqualTypeOf<string>();
    expectTypeOf<inferOutput<typeof utils.ticks>>().toEqualTypeOf<number>();
    expectTypeOf<inferError<typeof utils.version>>().toEqualTypeOf<RspcError<AppError>>();
    // @ts-expect-error namespaces are not procedures
    type _ = inferInput<typeof utils.users>;
  });

  it("types useSubscription from the procedure", () => {
    const utils = utilsFor(sseFetch().fetch);
    const use = () => useSubscription(utils.ticks, { input: 1 });
    expectTypeOf<ReturnType<typeof use>["data"]>().toEqualTypeOf<number | undefined>();
    expectTypeOf<ReturnType<typeof use>["error"]>().toEqualTypeOf<
      RspcError<AppError> | undefined
    >();
    const signal = AbortSignal.abort();
    const checks = [
      () => useSubscription(utils.ticks, skipToken),
      () => useSubscription(utils.ticks, { input: 1, reconnect: false }),
      // @ts-expect-error input must be a number
      () => useSubscription(utils.ticks, { input: "nope" }),
      // @ts-expect-error the hooks close the stream themselves
      () => useSubscription(utils.ticks, { input: 1, signal }),
      // @ts-expect-error only subscriptions are accepted
      () => useSubscription(utils.version, {}),
    ];
    expect(checks).toHaveLength(5);
  });
});

describe("resumable subscriptions & deterministic fault injection", () => {
  type ResumeError = { code: "CursorExpired" } | { code: "Boom" };
  type Feed<Extra = unknown> = Extra & {
    kind: "subscription";
    input: string;
    output: string;
    error: ResumeError;
  };
  type ResumableProcs = { feed: Feed<{ resumable: true }>; plain: Feed };

  const DONE = 'data: {"type":"done"}\n\n';
  const KEEPALIVE = ": keepalive\n\n";
  const item = (id: string | null, data: string) =>
    `${id === null ? "" : `id: ${id}\n`}data: {"type":"ok","data":"${data}"}\n\n`;
  const sse = (body: string) =>
    new Response(body, { headers: { "Content-Type": "text/event-stream" } });
  const json = (status: number, body: unknown) =>
    new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });

  function makeResumableUtils(fetch: FetchLike) {
    return createTanstackQueryUtils(
      createClient<ResumableProcs>({
        transport: httpTransport({
          url: "http://test/rspc",
          fetch,
          subscriptions: subscriptions(),
        }),
      }),
    );
  }

  /**
   * Run `feed` against scripted responses with a 10 ms retry-on-error policy, recording the
   * `Last-Event-ID` of every attempt and everything the subscription reports.
   */
  function runFeed(
    respond: (lastEventId: string | null, attempt: number) => Response,
    options: SubscribeOptions = {},
  ) {
    const log = {
      seen: [] as (string | null)[],
      items: [] as unknown[],
      ids: [] as string[],
      errors: [] as unknown[],
      completed: false,
      stop: () => {},
    };
    const utils = makeResumableUtils(async (_url, init) => {
      const lastEventId = new Headers(init?.headers).get("Last-Event-ID");
      log.seen.push(lastEventId);
      return respond(lastEventId, log.seen.length);
    });
    log.stop = runSubscription(
      utils.feed as unknown as SubscribableUtils,
      () => ({
        input: "room",
        onData: (value) => log.items.push(value),
        onEventId: (id) => log.ids.push(id),
        onError: (error) => log.errors.push(error),
        onComplete: () => {
          log.completed = true;
        },
        reconnect: (_, error) => (error ? 10 : false),
        ...options,
      }),
      () => {},
    );
    return log;
  }

  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("gates lastEventId/onEventId by resumable: true and excludes them from subscriptionHash", () => {
    const utils = makeResumableUtils(async () => sse(DONE));
    const proc = utils.feed as unknown as SubscribableUtils;
    expect(subscriptionHash(proc, { input: "a" })).toBe(
      subscriptionHash(proc, { input: "a", lastEventId: "1", onEventId() {} }),
    );
    expect(subscriptionHash(proc, { input: "a", lastEventId: "1" })).toBe(
      subscriptionHash(proc, { input: "a", lastEventId: "2" }),
    );
    const checks = [
      () => useSubscription(utils.feed, { input: "a", lastEventId: "1", onEventId: () => {} }),
      () => utils.feed.subscribe({ input: "a", lastEventId: "1", onEventId: () => {} }),
      // @ts-expect-error non-resumable useSubscription rejects lastEventId
      () => useSubscription(utils.plain, { input: "a", lastEventId: "1" }),
      // @ts-expect-error non-resumable useSubscription rejects onEventId
      () => useSubscription(utils.plain, { input: "a", onEventId: () => {} }),
      // @ts-expect-error non-resumable subscribe rejects lastEventId
      () => utils.plain.subscribe({ input: "a", lastEventId: "1" }),
    ];
    expect(checks).toHaveLength(5);
  });

  it("resumes mid-stream drops, pre-first-item drops, and drops right before done without loss or duplicates", async () => {
    const attempts = [
      // Drop before the first item: the retry must keep the initial seed.
      KEEPALIVE,
      // Seq 1 plus an ephemeral untracked item, then a mid-stream drop.
      item("1", "ev-1") + item(null, "typing"),
      // Seq 2 and a duplicate opaque id "3", then a drop right before done.
      item("2", "ev-2") + item("3", "ev-3a") + item("3", "ev-3b"),
      // Resuming from "3" yields only done.
      DONE,
    ];
    const feed = runFeed((_, attempt) => sse(attempts[attempt - 1]), { lastEventId: "0" });
    await vi.advanceTimersByTimeAsync(100);
    feed.stop();

    expect(feed.completed).toBe(true);
    expect(feed.seen).toEqual(["0", "0", "1", "3"]);
    expect(feed.items).toEqual(["ev-1", "typing", "ev-2", "ev-3a", "ev-3b"]);
    expect(feed.ids).toEqual(["1", "2", "3", "3"]);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("handles expired cursor 422 cleanly by default and supports explicit { delay, lastEventId: null } recovery", async () => {
    const respond = (lastEventId: string | null, attempt: number) => {
      if (lastEventId === "expired") {
        return json(422, { type: "error", error: { code: "CursorExpired" } });
      }
      // Drop once right after the reset: the cleared cursor must NOT regress to the stale seed.
      return sse(attempt === 2 ? KEEPALIVE : item("fresh-1", "snapshot") + DONE);
    };

    // 1. The default reconnect policy stops on 422 CursorExpired without retrying.
    const byDefault = runFeed(respond, { lastEventId: "expired", reconnect: undefined });
    await vi.advanceTimersByTimeAsync(5000);
    byDefault.stop();
    expect(byDefault.seen).toEqual(["expired"]);
    expect(byDefault.errors).toMatchObject([{ kind: "domain", error: { code: "CursorExpired" } }]);

    // 2. An explicit override clears the cursor (`lastEventId: null`), even across a later drop.
    const recovered = runFeed(respond, {
      lastEventId: "expired",
      reconnect: (_attempt, err) => {
        if (err?.kind === "domain" && (err.error as ResumeError).code === "CursorExpired") {
          return { delay: 10, lastEventId: null };
        }
        return err?.kind === "transport" && err.reconnectable ? 10 : false;
      },
    });
    await vi.advanceTimersByTimeAsync(100);
    recovered.stop();

    expect(recovered.completed).toBe(true);
    expect(recovered.seen).toEqual(["expired", null, null]);
    expect(recovered.items).toEqual(["snapshot"]);
    expect(recovered.ids).toEqual(["fresh-1"]);
  });

  it("does not poison cursor on malformed SSE id or throwing onData, and stops cleanly on dispose during backoff", async () => {
    const reportError = vi.fn();
    vi.stubGlobal("reportError", reportError);

    // 1. A throwing onData must NOT advance the cursor for that item, while the stream stays open.
    const throwing = runFeed(
      (_, attempt) =>
        sse(attempt === 1 ? item("1", "ok-1") + item("2", "fail-2") : item("2", "ok-2") + DONE),
      {
        onData(value) {
          if (value === "fail-2") throw new Error("render boom");
        },
      },
    );
    await vi.advanceTimersByTimeAsync(50);
    throwing.stop();
    // The cursor stayed at "1" (NOT "2") after item 2's onData threw, so the retry replayed from "1".
    expect(throwing.seen).toEqual([null, "1"]);
    expect(throwing.ids).toEqual(["1", "2"]);
    expect(reportError.mock.calls).toEqual([[new Error("render boom")]]);

    // 2. A malformed SSE id stops non-reconnectably without advancing the cursor or retrying.
    const malformed = runFeed(() => sse(item("good-1", "a") + item("bad id", "b")), {
      reconnect: undefined,
    });
    await vi.advanceTimersByTimeAsync(5000);
    malformed.stop();
    expect(malformed.seen).toEqual([null]);
    expect(malformed.ids).toEqual(["good-1"]);
    expect(malformed.errors).toMatchObject([{ kind: "transport", reconnectable: false }]);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("converges with zero loss across deterministic seeded multi-fault schedules", async () => {
    // Deterministic xorshift32 PRNG.
    let seed = 0x5eed1234;
    const nextRand = () => {
      seed ^= seed << 13;
      seed ^= seed >>> 17;
      seed ^= seed << 5;
      return (seed >>> 0) / 0x100000000;
    };

    const TOTAL = 12;
    const expected = Array.from({ length: TOTAL }, (_, i) => `ev-${i + 1}`);
    for (let trial = 0; trial < 40; trial++) {
      const feed = runFeed(
        (lastEventId) => {
          const start = lastEventId ? Number(lastEventId) : 0;
          const r = nextRand();
          // 503 Unavailable failure before the stream.
          if (r < 0.15) return json(503, { type: "failure", code: "Unavailable", message: "busy" });
          // Drop before emitting any item.
          if (r < 0.25) return sse(KEEPALIVE);
          const remaining = TOTAL - start;
          if (remaining <= 0) return sse(DONE);
          const take = Math.max(1, Math.floor(nextRand() * remaining) + 1);
          let wire = "";
          for (let seq = start + 1; seq <= start + take; seq++) {
            wire += item(String(seq), `ev-${seq}`);
            if (nextRand() < 0.3) wire += item(null, "ephemeral");
          }
          // Either drop before done or finish cleanly.
          if (start + take === TOTAL && nextRand() > 0.4) wire += DONE;
          return sse(wire);
        },
        { input: `trial-${trial}`, reconnect: (_, err) => (err ? 5 : false) },
      );
      await vi.advanceTimersByTimeAsync(2000);
      feed.stop();

      expect(feed.completed, `trial ${trial}`).toBe(true);
      expect(
        feed.items.filter((value) => value !== "ephemeral"),
        `trial ${trial}`,
      ).toEqual(expected);
      expect(feed.ids.at(-1), `trial ${trial}`).toBe(String(TOTAL));
      expect(vi.getTimerCount()).toBe(0);
    }
  });
});
