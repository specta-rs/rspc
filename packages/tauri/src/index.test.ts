import { createClient, RspcFrameworkError, withContext } from "@rspc/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { invokeMock, channels, MockChannel } = vi.hoisted(() => {
  const createdChannels: ChannelMock[] = [];
  let nextId = 1;

  class ChannelMock {
    id = nextId++;
    onmessage: (message: unknown) => void = () => {};

    constructor() {
      createdChannels.push(this);
    }
  }

  return {
    invokeMock: vi.fn(),
    channels: createdChannels,
    MockChannel: ChannelMock,
  };
});

vi.mock("@tauri-apps/api/core", () => ({
  invoke: invokeMock,
  Channel: MockChannel,
}));

const { tauriTransport } = await import("./index");

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockResolvedValue({ type: "started" });
  channels.length = 0;
});

const NOT_FOUND = {
  type: "failure",
  code: "NotFound",
  message: "procedure not found",
} as const;

const BAD_INPUT = {
  type: "failure",
  code: "BadInput",
  message: "invalid type: string",
} as const;

const BAD_CONTEXT = {
  type: "failure",
  code: "BadContext",
  message: "context missing",
  reason: "missing",
  key: "session",
} as const;

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function subscribe() {
  const events: string[] = [];
  const errors: unknown[] = [];
  const data: unknown[] = [];

  const sub = tauriTransport().subscription(["users", "live"], null, {
    onStarted: () => {
      events.push("started");
    },
    onData: (value) => {
      events.push("data");
      data.push(value);
    },
    onError: (err) => {
      events.push("error");
      errors.push(err);
    },
    onComplete: () => {
      events.push("complete");
    },
  });

  return { sub, events, errors, data };
}

describe("tauriTransport subscriptions", () => {
  it("cancels an overflowing iterator once after startup", async () => {
    const client = createClient<{
      live: { kind: "subscription"; input: null; output: number; error: never };
    }>({ transport: tauriTransport() });
    const stream = client.live.iterate(null, { capacity: 1 });
    const first = stream.next();
    const send = (data: number) =>
      channels[0].onmessage({
        envelope: { type: "ok", data },
      });
    send(1);
    expect((await first).value).toBe(1);
    send(2);
    expect(invokeMock).toHaveBeenCalledOnce();
    send(3);
    send(4);
    await expect(stream.next()).rejects.toThrow("subscription buffer overflow");
    expect((await stream.next()).done).toBe(true);
    expect(invokeMock).toHaveBeenCalledTimes(2);
    expect(invokeMock.mock.calls[1]?.[1].req.method).toBe("abort");
  });

  it("delivers an unknown-path failure via onError without onStarted and with undefined status", async () => {
    invokeMock.mockResolvedValueOnce({
      type: "failed",
      frame: { envelope: NOT_FOUND },
    });

    const { events, errors } = subscribe();

    await vi.waitFor(() => expect(events).toContain("error"));
    expect(events).not.toContain("started");
    expect(errors[0]).toBeInstanceOf(RspcFrameworkError);
    expect((errors[0] as RspcFrameworkError).code).toBe("NotFound");
    expect((errors[0] as RspcFrameworkError).status).toBeUndefined();
  });

  it("delivers a bad-input failure via onError without onStarted", async () => {
    invokeMock.mockResolvedValueOnce({
      type: "failed",
      frame: { envelope: BAD_INPUT },
    });

    const { events, errors } = subscribe();

    await vi.waitFor(() => expect(events).toContain("error"));
    expect(events).not.toContain("started");
    expect(errors[0]).toBeInstanceOf(RspcFrameworkError);
    expect((errors[0] as RspcFrameworkError).code).toBe("BadInput");
  });

  it("calls onStarted before buffered frames for a running subscription", async () => {
    const start = deferred<unknown>();
    invokeMock.mockResolvedValue({ type: "started" });
    invokeMock.mockReturnValueOnce(start.promise);

    const { events, data } = subscribe();
    const channel = channels.at(-1);
    expect(channel).toBeDefined();

    // Frames arrive before invoke resolves and must be buffered.
    channel?.onmessage({ envelope: { type: "ok", data: 1 } });
    channel?.onmessage({ envelope: { type: "done" } });
    expect(events).toEqual([]);

    start.resolve({ type: "started" });

    await vi.waitFor(() => expect(events).toContain("complete"));
    expect(events).toEqual(["started", "data", "complete"]);
    expect(data).toEqual([1]);
  });
});

describe("tauriTransport unary calls", () => {
  it("rejects with the pre-execution failure from the command result", async () => {
    invokeMock.mockResolvedValueOnce({
      type: "failed",
      frame: { envelope: NOT_FOUND },
    });

    const outcome = await Promise.race([
      tauriTransport()
        .query(["missing"], null)
        .then(
          () => "resolved",
          (err) => err,
        ),
      new Promise((resolve) => setTimeout(() => resolve("timeout"), 250)),
    ]);

    expect(outcome).toBeInstanceOf(RspcFrameworkError);
    expect((outcome as RspcFrameworkError).code).toBe("NotFound");
    expect((outcome as RspcFrameworkError).status).toBeUndefined();
  });

  it("resolves from a frame that arrives before invoke resolves", async () => {
    const start = deferred<unknown>();
    invokeMock.mockResolvedValue({ type: "started" });
    invokeMock.mockReturnValueOnce(start.promise);

    const result = tauriTransport().query(["version"], null);
    await vi.waitFor(() => expect(channels.length).toBe(1));
    const channel = channels.at(-1);
    channel?.onmessage({
      envelope: { type: "ok", data: "0.5.0" },
    });
    start.resolve({ type: "started" });

    await expect(result).resolves.toBe("0.5.0");
  });
});

describe("tauriTransport CallContext", () => {
  const metadata = {
    keys: {
      session: { secret: true },
      tenant: { secret: false },
    },
    procedures: [
      [["secret"], { session: true, tenant: false }],
      [["write"], { session: true }],
      [["public"], {}],
      [["live"], { session: true }],
    ] as const,
  };

  type Procedures = {
    secret: {
      kind: "query";
      input: null;
      output: string;
      error: never;
      context: { session: "secret"; tenant?: "public" };
    };
    write: {
      kind: "mutation";
      input: string;
      output: string;
      error: never;
      context: { session: "secret" };
    };
    public: {
      kind: "query";
      input: null;
      output: string;
      error: never;
    };
    live: {
      kind: "subscription";
      input: null;
      output: number;
      error: never;
      context: { session: "secret" };
    };
  };

  it("sends context as a plain JSON object and omits it when empty", async () => {
    const root = createClient<Procedures>({ transport: tauriTransport(), context: metadata });
    const scoped = withContext(root, {
      session: { id: "u1", value: async () => "raw-tok-1" },
      tenant: "acme",
    });

    const p1 = scoped.secret.query();
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    expect(invokeMock.mock.calls[0]?.[1].req).toEqual({
      method: "requestV3",
      params: {
        path: "secret",
        input: null,
        kind: "query",
        context: { session: "raw-tok-1", tenant: "acme" },
      },
    });
    channels[0].onmessage({ envelope: { type: "ok", data: "ok" } });
    await expect(p1).resolves.toBe("ok");

    // Public call omits `params.context` entirely.
    const p2 = scoped.public.query();
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
    expect(invokeMock.mock.calls[1]?.[1].req).toEqual({
      method: "requestV3",
      params: {
        path: "public",
        input: null,
        kind: "query",
      },
    });
    expect(invokeMock.mock.calls[1]?.[1].req.params).not.toHaveProperty("context");
    channels[1].onmessage({ envelope: { type: "ok", data: "pub" } });
    await expect(p2).resolves.toBe("pub");
  });

  it("sends resolved context on subscriptions", async () => {
    const root = createClient<Procedures>({ transport: tauriTransport(), context: metadata });
    const scoped = withContext(root, {
      session: { id: "u1", value: async () => "sub-tok" },
    });
    const received: number[] = [];
    scoped.live.subscribe(null, { onData: (v) => received.push(v) });
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    expect(invokeMock.mock.calls[0]?.[1].req).toEqual({
      method: "requestV3",
      params: {
        path: "live",
        input: null,
        kind: "subscription",
        context: { session: "sub-tok" },
      },
    });
    channels[0].onmessage({ envelope: { type: "ok", data: 7 } });
    await vi.waitFor(() => expect(received).toEqual([7]));
  });

  it("rejects non-string context values locally before JSON serialization", async () => {
    const transport = tauriTransport();
    await expect(
      transport.query(["secret"], null, {
        context: {
          keys: { session: { secret: true } },
          resolve: async () => ({ session: undefined as unknown as string }),
        },
      }),
    ).rejects.toMatchObject({
      kind: "framework",
      code: "BadContext",
      reason: "invalid",
      key: "session",
      status: undefined,
    });
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("classifies pre-execution BadContext failure on IPC mutation as write: rejected", async () => {
    invokeMock.mockResolvedValueOnce({
      type: "failed",
      frame: { envelope: BAD_CONTEXT },
    });
    const root = createClient<Procedures>({ transport: tauriTransport(), context: metadata });
    const scoped = withContext(root, {
      session: { id: "u1", value: async () => "tok" },
    });
    const outcome = await scoped.write.outcome("hello");
    expect(outcome.write).toBe("rejected");
    if (outcome.write === "rejected") {
      expect(outcome.failure).toMatchObject({
        kind: "framework",
        code: "BadContext",
        reason: "missing",
        key: "session",
        status: undefined,
      });
    }
  });
});

it("keeps typed middleware failures terminal even with buffered frames", async () => {
  const { events, errors } = subscribe();
  const ch = channels[0];
  ch.onmessage({
    envelope: { type: "middleware_error", error: "denied" },
  });
  ch.onmessage({ envelope: { type: "done" } });
  await vi.waitFor(() => expect(events).toEqual(["started", "error"]));
  expect(errors[0]).toMatchObject({
    kind: "middleware",
    error: "denied",
    status: undefined,
  });
  expect(invokeMock).toHaveBeenCalledTimes(1);
});

it("preserves application data resembling a legacy failure", async () => {
  const result = tauriTransport().query(["get"], null);
  await vi.waitFor(() => expect(channels.length).toBe(1));
  const error = { "~rspc": true, variant: "NotFound" };
  channels[0].onmessage({ envelope: { type: "error", error } });
  await expect(result).rejects.toMatchObject({ kind: "domain", error });
});

it("sends a versioned mutation once and keeps change metadata without refreshes", async () => {
  const result = tauriTransport().mutation(["write"], 1);
  await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
  expect(invokeMock.mock.calls[0]?.[1].req).toEqual({
    method: "requestV3",
    params: { path: "write", input: 1, kind: "mutation" },
  });
  const change = { tags: ["Item/1"], evict: [] };
  channels[0].onmessage({
    envelope: { type: "ok", data: null, change },
  });
  await expect(result).resolves.toEqual({
    data: null,
    change,
    refreshed: [],
  });
  expect(invokeMock).toHaveBeenCalledTimes(1);
});

it("cancels once even when unsubscribed before registration", async () => {
  const { sub, events } = subscribe();
  sub.unsubscribe();
  sub.unsubscribe();
  await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
  expect(invokeMock.mock.calls[1]?.[1].req).toEqual({
    method: "abort",
    params: channels[0].id,
  });
  expect(events).toEqual([]);
});

it("rejects HTTP-only call options before dispatching", async () => {
  const client = tauriTransport();
  await expect(
    client.mutation(["write"], null, { headers: { "x-example": "value" } }),
  ).rejects.toMatchObject({ kind: "framework", code: "BadContext", reason: "invalid" });
  await expect(client.query(["read"], null, { method: "POST" })).rejects.toMatchObject({
    kind: "framework",
    code: "BadContext",
    reason: "invalid",
  });
  const onError = vi.fn();
  client.subscription(["live"], null, { headers: { "x-example": "value" }, onError });
  await Promise.resolve();
  expect(onError).toHaveBeenCalledWith(expect.objectContaining({ code: "BadContext" }));
  expect(invokeMock).not.toHaveBeenCalled();
});

it("never retries a write on a version mismatch", async () => {
  invokeMock.mockRejectedValueOnce(new Error("unknown method"));
  await expect(tauriTransport().mutation(["write"], null)).rejects.toMatchObject({
    kind: "transport",
  });
  expect(invokeMock).toHaveBeenCalledTimes(1);
});

it("bounds frames before startup and aborts once registration succeeds", async () => {
  const start = deferred<unknown>();
  invokeMock.mockReturnValueOnce(start.promise);
  const { events, errors, sub } = subscribe();
  for (let i = 0; i < 1025; i++) channels.at(-1)?.onmessage({ envelope: { type: "ok", data: i } });
  expect(events).toEqual(["error"]);
  expect(errors[0]).toMatchObject({ kind: "transport", reconnectable: false });
  sub.unsubscribe();
  expect(invokeMock).toHaveBeenCalledTimes(1);
  start.resolve({ type: "started" });
  await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
  expect(invokeMock.mock.calls[1]?.[1].req.method).toBe("abort");
  expect(events).toEqual(["error"]);
});

describe("tauriTransport resumable subscriptions", () => {
  const frame = (envelope: unknown, eventId?: unknown) =>
    eventId === undefined ? { envelope } : { eventId, envelope };
  const ok = (data: unknown, eventId?: unknown) => frame({ type: "ok", data }, eventId);
  afterEach(() => vi.unstubAllGlobals());

  it("forwards lastEventId and fires onEventId strictly after onData only for tracked items", async () => {
    const log: string[] = [];
    tauriTransport().subscription(["feed"], "room-1", {
      lastEventId: "seq-10",
      onStarted: () => log.push("started"),
      onData: (v) => log.push(`data:${String(v)}`),
      onEventId: (id) => log.push(`id:${id}`),
      onComplete: () => log.push("complete"),
      onError: (err) => log.push(`error:${String(err)}`),
    });

    expect(invokeMock.mock.calls[0]?.[1].req).toEqual({
      method: "requestV3",
      params: { path: "feed", input: "room-1", kind: "subscription", lastEventId: "seq-10" },
    });

    const ch = channels[0];
    ch.onmessage(ok("a", "seq-11"));
    ch.onmessage(ok("ephemeral"));
    ch.onmessage(ok("b", "seq-12"));
    ch.onmessage(frame({ type: "done" }));

    await vi.waitFor(() => expect(log).toContain("complete"));
    expect(log).toEqual([
      "started",
      "data:a",
      "id:seq-11",
      "data:ephemeral",
      "data:b",
      "id:seq-12",
      "complete",
    ]);
  });

  it("rejects invalid outgoing lastEventId locally with BadInput without invoking Tauri", async () => {
    for (const bad of ["", "has space", "a,b", "a\nb", "x".repeat(1025)]) {
      const onError = vi.fn();
      tauriTransport().subscription(["feed"], null, { lastEventId: bad, onError });
      await Promise.resolve();
      expect(onError).toHaveBeenCalledWith(
        expect.objectContaining({ kind: "framework", code: "BadInput", status: undefined }),
      );
    }
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("fails non-reconnectably and cancels on malformed or disallowed incoming eventId without calling onEventId", async () => {
    const badFrames = [
      ...["", "a b", "a\0b", "x".repeat(1025), 42, null].map((eventId) => ok(1, eventId)),
      frame({ type: "done" }, "1"),
      frame({ type: "error", error: "x" }, "1"),
      frame({ type: "failure", code: "Unavailable", message: "down" }, "1"),
    ];

    for (const bad of badFrames) {
      invokeMock.mockClear();
      channels.length = 0;
      const onEventId = vi.fn();
      const errors: unknown[] = [];
      tauriTransport().subscription(["feed"], null, {
        onEventId,
        onError: (err) => errors.push(err),
      });
      await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
      channels[0].onmessage(bad);
      await vi.waitFor(() => expect(errors).toHaveLength(1));
      expect(errors[0]).toMatchObject({ kind: "transport", reconnectable: false });
      expect(onEventId).not.toHaveBeenCalled();
      expect(invokeMock).toHaveBeenCalledTimes(2);
      expect(invokeMock.mock.calls[1]?.[1].req.method).toBe("abort");
    }

    // Unary query carrying eventId must also reject with transport error.
    invokeMock.mockClear();
    channels.length = 0;
    const p = tauriTransport().query(["get"], null);
    await vi.waitFor(() => expect(channels.length).toBe(1));
    channels[0].onmessage(ok(7, "1"));
    await expect(p).rejects.toMatchObject({ kind: "transport", reconnectable: false });
  });

  it("never calls onEventId when onData throws", async () => {
    const reportError = vi.fn();
    vi.stubGlobal("reportError", reportError);
    const onEventId = vi.fn();
    tauriTransport().subscription(["feed"], null, {
      onData: () => {
        throw new Error("boom");
      },
      onEventId,
    });
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    channels[0].onmessage(ok(1, "seq-1"));
    await vi.waitFor(() => expect(reportError.mock.calls).toEqual([[new Error("boom")]]));
    expect(onEventId).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls[1]?.[1].req.method).toBe("abort");
  });
});
