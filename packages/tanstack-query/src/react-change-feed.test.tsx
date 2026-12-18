// @vitest-environment happy-dom

import {
  type ChangeFeedEvent,
  type ContextHeaderValue,
  contextHeader,
  createClient,
  type FetchLike,
  httpTransport,
  withContext,
} from "@rspc/client";
import { changeFeed } from "@rspc/client/sse";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, StrictMode, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { freshness } from "./freshness";
import { createTanstackQueryUtils } from "./index";
import { type ChangeFeedState, createRspcContext, useChangeFeed } from "./react";

// Required by React 19 `act()` in non-Jest test runners.
(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

type FeedProcs = {
  count: {
    kind: "query";
    input: null;
    output: number;
    error: string;
    context: { auth: ContextHeaderValue<"auth"> };
  };
};

interface OpenStream {
  url: string;
  auth: string | null;
  send: (chunk: string) => void;
  close: () => void;
  aborted: boolean;
}

function createFeedHarness() {
  const encoder = new TextEncoder();
  const streams: OpenStream[] = [];
  let nextStatus = 200;

  const fetchMock: FetchLike = async (url, init) => {
    if (url.includes("/_changes")) {
      if (nextStatus !== 200) {
        const status = nextStatus;
        return new Response("denied", { status, headers: { "content-type": "text/plain" } });
      }
      let ctrl!: ReadableStreamDefaultController<Uint8Array>;
      const rec: OpenStream = {
        url,
        auth: init?.headers?.get("authorization") ?? null,
        send: (chunk) => ctrl.enqueue(encoder.encode(chunk)),
        close: () => {
          try {
            ctrl.close();
          } catch {}
        },
        aborted: false,
      };
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          ctrl = controller;
          init?.signal?.addEventListener("abort", () => {
            rec.aborted = true;
            try {
              controller.close();
            } catch {}
          });
        },
      });
      streams.push(rec);
      return new Response(body, {
        status: 200,
        headers: { "content-type": "text/event-stream" },
      });
    }
    return new Response(
      JSON.stringify({
        type: "ok",
        data: 1,
        fresh: { scope: "s1", rev: "e1:0", tags: ["Count"], etag: "c-0" },
      }),
      { status: 200, headers: { "content-type": "application/json" } },
    );
  };

  const client = createClient<FeedProcs>({
    contextHeaders: { auth: "authorization" },
    procedureContext: [[["count"], [["auth", true]]]],
    features: { freshness: true },
    transport: httpTransport({
      url: "http://test/rpc",
      fetch: fetchMock,
      changeFeed: changeFeed({ reconnect: () => 5 }),
    }),
  });

  return {
    client,
    streams,
    setNextStatus: (status: number) => {
      nextStatus = status;
    },
  };
}

const tick = (ms = 15) => new Promise((r) => setTimeout(r, ms));

describe("@rspc/tanstack-query/react useChangeFeed & <RspcProvider changeFeed>", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    await tick(5);
    container.remove();
  });

  it("opens exactly 1 SSE connection under React 19 <StrictMode>, shares across mounts, and tracks live/resync/reconnect states", async () => {
    const { client, streams, setNextStatus } = createFeedHarness();
    const view = withContext(client, {
      auth: contextHeader("auth", { id: "alice", value: () => "tok-1" }),
    });
    const api = createTanstackQueryUtils(view, { freshness: freshness() });
    const qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });

    const seenStates: ChangeFeedState[] = [];
    const seenEvents: ChangeFeedEvent[] = [];

    function Listener({ tag }: { tag: string }) {
      const feed = useChangeFeed(api, {
        onEvent: (ev) => seenEvents.push(ev),
      });
      if (tag === "primary") seenStates.push(feed);
      return <span data-tag={tag}>{`${feed.status}:${feed.resyncCount}`}</span>;
    }

    await act(async () => {
      root.render(
        <StrictMode>
          <QueryClientProvider client={qc}>
            <Listener tag="primary" />
            <Listener tag="secondary" />
          </QueryClientProvider>
        </StrictMode>,
      );
    });
    await tick();

    // StrictMode double-effect + 2 mounted components MUST still result in exactly 1 SSE fetch!
    expect(streams).toHaveLength(1);
    expect(streams[0]?.auth).toBe("tok-1");
    expect(seenStates.at(-1)?.status).toBe("connecting");

    // Server sends `ready` -> status transitions to `live` with scope populated.
    await act(async () => {
      streams[0].send('event: ready\nid: e1:0\ndata: {"scope":"s1","rev":"e1:0"}\n\n');
      await tick();
    });
    expect(seenStates.at(-1)?.status).toBe("live");
    expect(seenStates.at(-1)?.scope).toBe("s1");
    expect(seenEvents.some((e) => e.type === "ready")).toBe(true);

    // Server sends standalone `resync` -> increments resyncCount and returns to `live` once settled.
    await act(async () => {
      streams[0].send('event: resync\nid: e1:5\ndata: {"scope":"s1","rev":"e1:5"}\n\n');
      await tick();
    });
    expect(seenStates.at(-1)?.status).toBe("live");
    expect(seenStates.at(-1)?.resyncCount).toBe(1);

    // Force a failed reconnect -> transitions to `reconnecting` with failureCount > 0.
    setNextStatus(503);
    await act(async () => {
      streams[0].close();
      await tick(30);
    });
    expect(seenStates.at(-1)?.status).toBe("reconnecting");
    expect(seenStates.at(-1)?.failureCount).toBeGreaterThanOrEqual(1);
    expect(seenStates.at(-1)?.error).not.toBeNull();

    // Recover and call manual reconnect() -> opens fresh stream and returns to `live`.
    setNextStatus(200);
    await act(async () => {
      seenStates.at(-1)?.reconnect();
      await tick(20);
    });
    expect(streams.length).toBeGreaterThanOrEqual(2);
    await act(async () => {
      streams.at(-1)!.send('event: ready\nid: e1:5\ndata: {"scope":"s1","rev":"e1:5"}\n\n');
      await tick();
    });
    expect(seenStates.at(-1)?.status).toBe("live");
    expect(seenStates.at(-1)?.failureCount).toBe(0);
    qc.clear();
  });

  it("handles enabled toggling, callback updates without reconnect, token rotation, and identity switch without carrying old cursor", async () => {
    const { client, streams } = createFeedHarness();
    const qc = new QueryClient();
    const calls: string[] = [];
    let latestState!: ChangeFeedState;
    let setEnabledExternal!: (v: boolean) => void;
    let setUserExternal!: (v: { id: string; token: string; label: string }) => void;

    function App() {
      const [enabled, setEnabled] = useState(true);
      const [user, setUser] = useState({ id: "alice", token: "tok-a1", label: "L1" });
      setEnabledExternal = setEnabled;
      setUserExternal = setUser;

      const view = withContext(client, {
        auth: contextHeader("auth", { id: user.id, value: () => user.token }),
      });
      const api = createTanstackQueryUtils(view, { freshness: freshness() });
      latestState = useChangeFeed(api, {
        enabled,
        onEvent: (ev) => calls.push(`${user.label}:${ev.type}`),
      });
      return <div>{latestState.status}</div>;
    }

    await act(async () => {
      root.render(
        <QueryClientProvider client={qc}>
          <App />
        </QueryClientProvider>,
      );
    });
    await tick();
    expect(streams).toHaveLength(1);
    expect(streams[0]?.auth).toBe("tok-a1");

    await act(async () => {
      streams[0].send('event: ready\nid: e1:4\ndata: {"scope":"alice","rev":"e1:4"}\n\n');
      await tick();
    });
    expect(latestState.status).toBe("live");

    // 1. Callback-only + token rotation (same public ID "alice") MUST NOT reconnect!
    await act(async () => {
      setUserExternal({ id: "alice", token: "tok-a2", label: "L2" });
    });
    await tick();
    expect(streams).toHaveLength(1);
    await act(async () => {
      streams[0].send(
        'event: change\nid: e1:5\ndata: {"scope":"alice","from":"e1:4","rev":"e1:5","tags":["Count"],"evict":[]}\n\n',
      );
      await tick();
    });
    // Latest callback closure observed the event!
    expect(calls).toContain("L2:change");

    // When the connection drops & reconnects, the rotated token ("tok-a2") is used!
    await act(async () => {
      streams[0].close();
      await tick(25);
    });
    expect(streams).toHaveLength(2);
    expect(streams[1]?.auth).toBe("tok-a2");

    // 2. Switching identity ("alice" -> "bob") tears down alice and opens bob WITHOUT carrying alice's cursor!
    await act(async () => {
      setUserExternal({ id: "bob", token: "tok-b1", label: "B1" });
    });
    await tick(20);
    expect(streams).toHaveLength(3);
    expect(streams[1]?.aborted).toBe(true);
    expect(streams[2]?.auth).toBe("tok-b1");
    expect(streams[2]?.url).not.toContain("after=e1");

    // 3. Disabling disconnects and transitions immediately to "idle".
    await act(async () => {
      setEnabledExternal(false);
    });
    await tick();
    expect(latestState.status).toBe("idle");
    expect(streams[2]?.aborted).toBe(true);
    qc.clear();
  });

  it("mounts changeFeed via <RspcProvider changeFeed>, keeps inline freshness() memo-stable, and does not require QueryClientProvider when changeFeed is omitted", async () => {
    const { client, streams } = createFeedHarness();
    const ctx = createRspcContext<FeedProcs>();
    const qc = new QueryClient();
    const observedUtils: unknown[] = [];
    let bumpParent!: () => void;

    function Child() {
      observedUtils.push(ctx.useRspc());
      return <span />;
    }

    const view = withContext(client, { auth: contextHeader("auth", "tok-p") });

    function Wrapper() {
      const [n, setN] = useState(0);
      bumpParent = () => setN((v) => v + 1);
      return (
        <QueryClientProvider client={qc}>
          {/* Inline freshness() on every render MUST keep memoized utils stable via engine.key! */}
          <ctx.RspcProvider client={view} freshness={freshness()} changeFeed>
            <Child />
            <span>{n}</span>
          </ctx.RspcProvider>
        </QueryClientProvider>
      );
    }

    await act(async () => {
      root.render(<Wrapper />);
    });
    await tick();
    expect(streams).toHaveLength(1);
    expect(observedUtils).toHaveLength(1);

    await act(async () => {
      bumpParent();
    });
    await tick();
    expect(streams).toHaveLength(1);
    expect(observedUtils).toHaveLength(2);
    expect(observedUtils[1]).toBe(observedUtils[0]);

    // Plain <RspcProvider> WITHOUT changeFeed MUST work even outside <QueryClientProvider>!
    const plainClient = createClient<{
      ping: { kind: "query"; input: null; output: string; error: never };
    }>({
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async () => new Response(JSON.stringify({ type: "ok", data: "pong" })),
      }),
    });
    const plainCtx = createRspcContext<{
      ping: { kind: "query"; input: null; output: string; error: never };
    }>();
    await act(async () => {
      root.render(
        <plainCtx.RspcProvider client={plainClient}>
          <span>plain-ok</span>
        </plainCtx.RspcProvider>,
      );
    });
    expect(container.textContent).toContain("plain-ok");
    qc.clear();
  });

  it("throws a clear TypeError when useChangeFeed is called on plain utils without freshness()", async () => {
    const plainClient = createClient<{
      ping: { kind: "query"; input: null; output: string; error: never };
    }>({
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async () => new Response(JSON.stringify({ type: "ok", data: "pong" })),
      }),
    });
    const plainUtils = createTanstackQueryUtils(plainClient);
    const qc = new QueryClient();
    const consoleErr = vi.spyOn(console, "error").mockImplementation(() => {});
    function Bad() {
      useChangeFeed(plainUtils);
      return null;
    }
    try {
      let caught: unknown;
      try {
        await act(async () => {
          root.render(
            <QueryClientProvider client={qc}>
              <Bad />
            </QueryClientProvider>,
          );
        });
      } catch (err) {
        caught = err;
      }
      expect(caught).toBeInstanceOf(TypeError);
      expect((caught as Error).message).toMatch(/useChangeFeed requires a freshness engine/);
    } finally {
      consoleErr.mockRestore();
      qc.clear();
    }
  });
});
