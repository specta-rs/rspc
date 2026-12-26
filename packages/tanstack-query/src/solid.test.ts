import {
  type ChangeFeedEvent,
  type ContextHeaderValue,
  contextHeader,
  createClient,
  type FetchLike,
  httpTransport,
  withContext,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { QueryClient, skipToken } from "@tanstack/query-core";
import { createRoot, createSignal } from "solid-js";
import { describe, expect, it } from "vitest";

import { freshness } from "./freshness";
import { createLiveFeedHarness } from "./freshness.test-helpers";
import { createTanstackQueryUtils } from "./index";
import { createChangeFeed, createSubscription } from "./solid";

type Procedures = {
  ticks: {
    kind: "subscription";
    input: number;
    output: number;
    error: { code: "Boom" };
  };
  maybeTicks: {
    kind: "subscription";
    input: number | null;
    output: number;
    error: { code: "Boom" };
  };
};

function setup(offline = false) {
  const requests: string[] = [];
  const aborted: string[] = [];
  const fetch: FetchLike = async (url, init) => {
    requests.push(url);
    if (offline) throw new Error("offline");
    const count = JSON.parse(new URL(url, "http://test").searchParams.get("input")!) as number;
    const enc = new TextEncoder();
    const body = new ReadableStream({
      start(controller) {
        for (let i = 0; i < count; i++) {
          controller.enqueue(enc.encode(`data: {"type":"ok","data":${count * 10 + i}}\n\n`));
        }
        init?.signal?.addEventListener("abort", () => {
          aborted.push(url);
          try {
            controller.close();
          } catch {}
        });
      },
    });
    return new Response(body, {
      status: 200,
      headers: { "Content-Type": "text/event-stream" },
    });
  };
  const utils = createTanstackQueryUtils(
    createClient<Procedures>({
      transport: httpTransport({
        url: "http://test/rspc",
        fetch,
        subscriptions: subscriptions(),
      }),
    }),
  );
  return { utils, requests, aborted };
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

describe("createSubscription", () => {
  it("cancels a pending reconnect when the input changes", async () => {
    const { utils, requests } = setup(true);
    const [input, setInput] = createSignal(1);
    const errors: number[] = [];
    const dispose = createRoot((disposeRoot) => {
      createSubscription(utils.ticks, () => {
        const value = input();
        return {
          input: value,
          onError: () => errors.push(value),
          reconnect: () => (value === 1 ? 100 : false),
        };
      });
      return disposeRoot;
    });
    try {
      await waitFor(() => errors.length === 1);
      setInput(2);
      await waitFor(() => errors.length === 2);
      await new Promise((resolve) => setTimeout(resolve, 150));
      const inputs = requests.map((url) => new URL(url).searchParams.get("input"));
      expect(inputs).toEqual(["1", "2"]);
      expect(errors).toEqual([1, 2]);
    } finally {
      dispose();
    }
  });
  it("follows the reactive input and closes the stream on dispose", async () => {
    const { utils, requests, aborted } = setup();
    const [input, setInput] = createSignal<number | typeof skipToken>(skipToken);
    const seen: number[] = [];

    const { sub, dispose } = createRoot((disposeRoot) => ({
      dispose: disposeRoot,
      sub: createSubscription(utils.ticks, () => {
        const value = input();
        return value === skipToken ? skipToken : { input: value, onData: (v) => seen.push(v) };
      }),
    }));

    await new Promise((r) => setTimeout(r, 10));
    expect(sub.status).toBe("idle");
    expect(requests).toHaveLength(0);

    setInput(2);
    await waitFor(() => sub.data === 21);
    expect(sub.status).toBe("active");
    expect(requests).toHaveLength(1);

    setInput(3);
    await waitFor(() => sub.data === 32);
    expect(aborted).toHaveLength(1);
    expect(requests).toHaveLength(2);

    dispose();
    await waitFor(() => aborted.length === 2);
    expect(seen).toEqual([20, 21, 30, 31, 32]);
  });

  it("reports connecting before the effect runs", () => {
    const { utils } = setup();
    // Read during setup, as a component body or SSR would, before effects flush.
    const { initial, dispose } = createRoot((disposeRoot) => {
      const sub = createSubscription(utils.ticks, () => ({ input: 1 }));
      const skipped = createSubscription(utils.ticks, () => skipToken);
      return { dispose: disposeRoot, initial: [sub.status, skipped.status] };
    });
    expect(initial).toEqual(["connecting", "idle"]);
    dispose();
  });

  it("drops the previous input when the options become undefined", async () => {
    const { utils, requests, aborted } = setup();
    const [input, setInput] = createSignal<number | undefined>(2);

    const { sub, dispose } = createRoot((disposeRoot) => ({
      dispose: disposeRoot,
      sub: createSubscription(utils.maybeTicks, () => {
        const value = input();
        return value === undefined ? undefined : { input: value };
      }),
    }));

    await waitFor(() => sub.data === 21);
    setInput(undefined);
    await waitFor(() => requests.length === 2);
    expect(aborted).toHaveLength(1);
    expect(new URL(requests[1], "http://test").searchParams.get("input")).not.toBe("2");
    dispose();
  });

  it("does not resubscribe when only the callbacks change", async () => {
    const { utils, requests } = setup();
    const [label, setLabel] = createSignal("a");
    const seen: string[] = [];

    const { sub, dispose } = createRoot((disposeRoot) => ({
      dispose: disposeRoot,
      sub: createSubscription(utils.ticks, () => {
        const current = label();
        return { input: 2, onData: (v) => seen.push(`${current}${v}`) };
      }),
    }));

    await waitFor(() => sub.data === 21);
    setLabel("b");
    await new Promise((r) => setTimeout(r, 20));
    expect(requests).toHaveLength(1);
    expect(seen).toEqual(["a20", "a21"]);
    dispose();
  });

  it("resumes without reconnect loops when storing onEventId in a Solid signal and resets cursor on input switch", async () => {
    type ResumableSolid = {
      feed: { kind: "subscription"; input: string; output: string; error: never; resumable: true };
    };
    const seen: { room: string; lastEventId: string | null }[] = [];
    const utils = createTanstackQueryUtils(
      createClient<ResumableSolid>({
        transport: httpTransport({
          url: "http://test/rspc",
          subscriptions: subscriptions(),
          fetch: async (url, init) => {
            const room = JSON.parse(new URL(url).searchParams.get("input")!) as string;
            const lastEventId = new Headers(init?.headers).get("Last-Event-ID");
            seen.push({ room, lastEventId });
            // Room "a" resumes at seq 2 after "a1". Only the very first stream drops mid-stream.
            const seq = lastEventId === "a1" ? 2 : 1;
            const item = `id: ${room}${seq}\ndata: {"type":"ok","data":"${room}-${seq}"}\n\n`;
            return new Response(item + (seen.length === 1 ? "" : 'data: {"type":"done"}\n\n'), {
              headers: { "Content-Type": "text/event-stream" },
            });
          },
        }),
      }),
    );

    const [room, setRoom] = createSignal("a");
    const [cursor, setCursor] = createSignal<string | undefined>(undefined);
    const received: string[] = [];

    const { sub, dispose } = createRoot((disposeRoot) => ({
      dispose: disposeRoot,
      sub: createSubscription(utils.feed, () => ({
        input: room(),
        lastEventId: cursor(),
        onData: (v) => received.push(v),
        onEventId: (id) => setCursor(id),
        reconnect: (_, err) => (err ? 5 : false),
      })),
    }));

    try {
      await waitFor(() => sub.status === "complete" && sub.data === "a-2");
      expect(received).toEqual(["a-1", "a-2"]);
      expect(cursor()).toBe("a2");
      // Updating `cursor` signal via `onEventId` must NOT cause extra fetches!
      expect(seen).toEqual([
        { room: "a", lastEventId: null },
        { room: "a", lastEventId: "a1" },
      ]);

      // Switching input room clears `cursor` (caller resets external seed when switching room)
      // and opens a fresh identity with no stale cursor carried over.
      setCursor(undefined);
      setRoom("b");
      await waitFor(() => sub.status === "complete" && sub.data === "b-1");
      expect(seen.at(-1)).toEqual({ room: "b", lastEventId: null });
    } finally {
      dispose();
    }
  });
});

it("tracks a bound procedure accessor by root and ID, reading the latest provider on reconnect", async () => {
  const requests: string[] = [];
  const closes: (() => void)[] = [];
  const root = createClient<{
    ticks: Procedures["ticks"] & {
      context: { auth: ContextHeaderValue<"auth"> };
    };
  }>({
    contextHeaders: { auth: "authorization" },
    procedureContext: [[["ticks"], [["auth", true]]]],
    transport: httpTransport({
      url: "/rpc",
      subscriptions: subscriptions(),
      fetch: async (_, init) => {
        requests.push(new Headers(init?.headers).get("authorization")!);
        return new Response(
          new ReadableStream({
            start(controller) {
              closes.push(() => controller.close());
            },
          }),
          { headers: { "content-type": "text/event-stream" } },
        );
      },
    }),
  });
  const view = (id: string, value: string) =>
    createTanstackQueryUtils(
      withContext(root, {
        auth: contextHeader("auth", { id, value: () => value }),
      }),
    );
  const [api, setApi] = createSignal({ utils: view("alice", "one") });
  const dispose = createRoot((disposeRoot) => {
    createSubscription(
      () => api().utils.ticks,
      () => ({ input: 1, reconnect: () => 0 }),
    );
    return disposeRoot;
  });
  try {
    await waitFor(() => requests.length === 1);
    setApi({ utils: view("alice", "two") });
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(requests).toEqual(["one"]);
    closes[0]();
    await waitFor(() => requests.length === 2);
    setApi({ utils: view("bob", "three") });
    await waitFor(() => requests.length === 3);
    expect(requests).toEqual(["one", "two", "three"]);
  } finally {
    dispose();
  }
});

describe("createChangeFeed", () => {
  it("tracks reactive status, shares connections, handles token rotation, identity switch, enabled toggle, and disposal", async () => {
    const { client: root, streams } = createLiveFeedHarness();
    const queryClient = new QueryClient();
    const makeUtils = (id: string, token: string) =>
      createTanstackQueryUtils(
        withContext(root, { auth: contextHeader("auth", { id, value: () => token }) }),
        { freshness: freshness() },
      );

    const [api, setApi] = createSignal({ utils: makeUtils("alice", "tok-1") });
    const [enabled, setEnabled] = createSignal(true);
    const [label, setLabel] = createSignal("L1");
    const events: string[] = [];

    const { feed, dispose } = createRoot((disposeRoot) => {
      const primary = createChangeFeed(
        () => api().utils.changes,
        () => {
          const tag = label();
          return {
            queryClient,
            enabled: enabled(),
            reconnect: () => 5,
            onEvent: (ev: ChangeFeedEvent) => events.push(`${tag}:${ev.type}`),
          };
        },
      );
      createChangeFeed(
        () => api().utils.changes,
        () => ({ queryClient, enabled: enabled() }),
      );
      return { feed: primary, dispose: disposeRoot };
    });

    try {
      await waitFor(() => streams.length === 1);
      expect([feed.status, streams[0]?.auth]).toEqual(["connecting", "tok-1"]);

      streams[0].send({ type: "ready", scope: "alice", rev: "e1:0" });
      await waitFor(() => feed.status === "live");
      expect(feed.scope).toBe("alice");

      streams[0].send({ type: "resync", scope: "alice", rev: "e1:2" });
      await waitFor(() => feed.resyncCount === 1 && feed.status === "live");

      setLabel("L2");
      setApi({ utils: makeUtils("alice", "tok-2") });
      await new Promise((r) => setTimeout(r, 15));
      expect(streams).toHaveLength(1);
      streams[0].send({
        type: "change",
        event: { scope: "alice", from: "e1:2", rev: "e1:3", tags: ["Count"], evict: [] },
      });
      await waitFor(() => events.includes("L2:change"));

      feed.reconnect();
      await waitFor(() => streams.length === 2);
      expect(streams[1]?.auth).toBe("tok-2");

      setApi({ utils: makeUtils("bob", "tok-b") });
      await waitFor(() => streams.length === 3);
      expect(streams[1]?.aborted).toBe(true);
      expect(streams[2]?.auth).toBe("tok-b");
      expect(streams[2]?.lastEventId).toBeNull();

      setEnabled(false);
      await waitFor(() => feed.status === "idle");
      expect(streams[2]?.aborted).toBe(true);
    } finally {
      dispose();
      await new Promise((r) => setTimeout(r, 5));
      queryClient.clear();
    }
  });

  it("throws when called on plain utils without freshness()", () => {
    const plain = createTanstackQueryUtils(
      createClient<{
        ping: { kind: "query"; input: null; output: string; error: never };
        changes: {
          kind: "subscription";
          input: null;
          output: ChangeFeedEvent;
          error: never;
          resumable: true;
        };
      }>({
        transport: httpTransport({
          url: "http://test/rpc",
          fetch: async () => new Response(JSON.stringify({ type: "ok", data: "ok" })),
        }),
      }),
    );
    const queryClient = new QueryClient();
    expect(() =>
      createRoot((dispose) => {
        try {
          // @ts-expect-error unary-only client does not support subscriptions
          createChangeFeed(plain.changes, () => ({ queryClient }));
        } finally {
          dispose();
        }
      }),
    ).toThrow(/createChangeFeed requires a freshness engine/);
  });
});
