// @vitest-environment happy-dom

import {
  type ChangeFeedEvent,
  type ContextProvider,
  createClient,
  httpTransport,
  withContext,
} from "@rspc/client";
import {
  QueryClient,
  QueryClientProvider,
  useMutation,
  useMutationState,
  useQuery,
} from "@tanstack/react-query";
import { act, StrictMode, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { freshness } from "./freshness";
import {
  createLiveFeedHarness,
  type LiveFeedTestProcedures,
  type MockFeedStream,
  tick,
} from "./freshness.test-helpers";
import { createTanstackQueryUtils, pending } from "./index";
import { type ChangeFeedState, createRspcContext, useChangeFeed } from "./react";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("@rspc/tanstack-query/react useChangeFeed & <RspcProvider changeFeed>", () => {
  let container: HTMLDivElement;
  let root: Root;
  let qc: QueryClient;

  const send = (stream: MockFeedStream, ev: ChangeFeedEvent) =>
    act(async () => {
      stream.send(ev);
      await tick(15);
    });

  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    qc = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });
  });

  afterEach(async () => {
    await act(async () => root.unmount());
    await tick(5);
    qc.clear();
    container.remove();
  });

  it("opens 1 SSE connection under <StrictMode>, shares across mounts, and tracks live/resync/reconnect states", async () => {
    const { client, streams, setNextStatus } = createLiveFeedHarness();
    const api = createTanstackQueryUtils(
      withContext(client, { auth: { id: "alice", value: () => "tok-1" } }),
      { freshness: freshness() },
    );
    const seenStates: ChangeFeedState[] = [];
    const seenEvents: ChangeFeedEvent[] = [];

    function Listener({ tag }: { tag: string }) {
      const feed = useChangeFeed(api.changes, {
        reconnect: () => 5,
        onEvent: (ev) => seenEvents.push(ev),
      });
      if (tag === "primary") seenStates.push(feed);
      return <span>{`${feed.status}:${feed.resyncCount}`}</span>;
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
    await tick(15);
    expect([streams.length, streams[0]?.auth, seenStates.at(-1)?.status]).toEqual([
      1,
      "Bearer tok-1",
      "connecting",
    ]);

    await send(streams[0], { type: "ready", scope: "s1", rev: "e1:0" });
    expect([seenStates.at(-1)?.status, seenStates.at(-1)?.scope]).toEqual(["live", "s1"]);
    expect(seenEvents.some((e) => e.type === "ready")).toBe(true);

    await send(streams[0], { type: "resync", scope: "s1", rev: "e1:5" });
    expect([seenStates.at(-1)?.status, seenStates.at(-1)?.resyncCount]).toEqual(["live", 1]);

    setNextStatus(503);
    await act(async () => {
      streams[0].close();
      await tick(30);
    });
    expect(seenStates.at(-1)?.status).toBe("reconnecting");
    expect(seenStates.at(-1)?.failureCount).toBeGreaterThanOrEqual(1);
    expect(seenStates.at(-1)?.error).not.toBeNull();

    setNextStatus(200);
    await act(async () => {
      seenStates.at(-1)?.reconnect();
      await tick(20);
    });
    await send(streams.at(-1)!, { type: "ready", scope: "s1", rev: "e1:5" });
    expect([seenStates.at(-1)?.status, seenStates.at(-1)?.failureCount]).toEqual(["live", 0]);
  });

  it("handles enabled toggle, callback updates, token rotation, and identity switch without cursor leak", async () => {
    const { client, streams } = createLiveFeedHarness();
    const calls: string[] = [];
    let latestState!: ChangeFeedState;
    let setEnabledExt!: (v: boolean) => void;
    let setUserExt!: (v: { id: string; token: string; label: string }) => void;

    function App() {
      const [enabled, setEnabled] = useState(true);
      const [user, setUser] = useState({ id: "alice", token: "tok-a1", label: "L1" });
      setEnabledExt = setEnabled;
      setUserExt = setUser;
      const api = createTanstackQueryUtils(
        withContext(client, {
          auth: { id: user.id, value: () => user.token },
        }),
        { freshness: freshness() },
      );
      latestState = useChangeFeed(api.changes, {
        enabled,
        reconnect: () => 5,
        onEvent: (ev) => calls.push(`${user.label}:${ev.type}`),
      });
      return <div>{latestState.status}</div>;
    }

    await act(async () =>
      root.render(
        <QueryClientProvider client={qc}>
          <App />
        </QueryClientProvider>,
      ),
    );
    await tick(15);
    await send(streams[0], { type: "ready", scope: "alice", rev: "e1:4" });
    expect(latestState.status).toBe("live");

    // Same-ID token rotation + callback update must NOT reconnect.
    await act(async () => setUserExt({ id: "alice", token: "tok-a2", label: "L2" }));
    await tick(15);
    expect(streams).toHaveLength(1);
    await send(streams[0], {
      type: "change",
      event: { scope: "alice", from: "e1:4", rev: "e1:5", tags: ["Count"], evict: [] },
    });
    expect(calls).toContain("L2:change");

    // Reconnect picks up rotated token.
    await act(async () => {
      streams[0].close();
      await tick(25);
    });
    expect(streams[1]?.auth).toBe("Bearer tok-a2");

    // Identity switch tears down alice and opens bob WITHOUT alice's cursor.
    await act(async () => setUserExt({ id: "bob", token: "tok-b1", label: "B1" }));
    await tick(20);
    expect([streams[1]?.aborted, streams[2]?.auth, streams[2]?.lastEventId]).toEqual([
      true,
      "Bearer tok-b1",
      null,
    ]);

    await act(async () => setEnabledExt(false));
    await tick(15);
    expect([latestState.status, streams[2]?.aborted]).toEqual(["idle", true]);
  });

  it("mounts via <RspcProvider changeFeed>, keeps inline freshness() memo-stable, and rejects plain utils", async () => {
    const { client, streams } = createLiveFeedHarness();
    const ctx = createRspcContext<LiveFeedTestProcedures, { auth: ContextProvider }>();
    const observedUtils: unknown[] = [];
    let bump!: () => void;
    const view = withContext(client, { auth: { id: "p", value: () => "tok-p" } });

    function Child() {
      observedUtils.push(ctx.useRspc());
      return <span />;
    }
    function Wrapper() {
      const [n, setN] = useState(0);
      bump = () => setN((v) => v + 1);
      return (
        <QueryClientProvider client={qc}>
          <ctx.RspcProvider client={view} freshness={freshness()} changeFeed={(api) => api.changes}>
            <Child />
            <span>{n}</span>
          </ctx.RspcProvider>
        </QueryClientProvider>
      );
    }

    await act(async () => root.render(<Wrapper />));
    await tick(15);
    await act(async () => bump());
    await tick(15);
    expect(streams).toHaveLength(1);
    expect(observedUtils[1]).toBe(observedUtils[0]);

    // Plain <RspcProvider> without changeFeed works outside <QueryClientProvider>.
    type Plain = {
      ping: { kind: "query"; input: null; output: string; error: never };
      changes: {
        kind: "subscription";
        input: null;
        output: ChangeFeedEvent;
        error: never;
        resumable: true;
      };
    };
    const plainClient = createClient<Plain>({
      transport: httpTransport({
        url: "http://test/rpc",
        fetch: async () => new Response(JSON.stringify({ type: "ok", data: "pong" })),
      }),
    });
    const plainCtx = createRspcContext<Plain, unknown, false>();
    await act(async () =>
      root.render(
        <plainCtx.RspcProvider client={plainClient}>
          <span>plain-ok</span>
        </plainCtx.RspcProvider>,
      ),
    );
    expect(container.textContent).toContain("plain-ok");

    // Calling useChangeFeed on plain utils throws actionable TypeError.
    const plainUtils = createTanstackQueryUtils(plainClient);
    const spy = vi.spyOn(console, "error").mockImplementation(() => {});
    function Bad() {
      // @ts-expect-error unary-only client does not support subscriptions
      useChangeFeed(plainUtils.changes);
      return null;
    }
    try {
      await expect(
        act(async () =>
          root.render(
            <QueryClientProvider client={qc}>
              <Bad />
            </QueryClientProvider>,
          ),
        ),
      ).rejects.toThrow(/useChangeFeed requires a freshness engine/);
    } finally {
      spy.mockRestore();
    }
  });

  it("renders optimistic state via useMutationState(pending()) under <StrictMode> with zero rollback flash across lost-ack and scoped edits", async () => {
    type P = {
      doc: { kind: "query"; input: null; output: string; error: never };
      flaky: { kind: "query"; input: null; output: string; error: never };
      rename: { kind: "mutation"; input: { title: string }; output: string; error: never };
    };
    let serverTitle = "A";
    let dropNextWrite = false;
    let failFlaky = false;
    let slowDocGet: PromiseWithResolvers<Response> | undefined;
    let slowWrite: PromiseWithResolvers<void> | undefined;
    const json = (body: unknown) =>
      new Response(JSON.stringify(body), {
        status: 200,
        headers: { "content-type": "application/json" },
      });

    const client = createClient<P>({
      transport: httpTransport({
        url: "http://test/rpc",
        async fetch(url, init) {
          if (url.includes("/doc")) {
            if (slowDocGet) {
              const g = slowDocGet;
              slowDocGet = undefined;
              return g.promise;
            }
            return json({ type: "ok", data: serverTitle });
          }
          if (url.includes("/flaky")) {
            if (failFlaky) throw new TypeError("flaky failed");
            return json({ type: "ok", data: "ok" });
          }
          const { input } = JSON.parse(String(init?.body)) as { input: { title: string } };
          if (slowWrite) {
            const g = slowWrite;
            slowWrite = undefined;
            await g.promise;
          }
          serverTitle = input.title;
          if (dropNextWrite) {
            dropNextWrite = false;
            throw new TypeError("lost ack after commit");
          }
          return json({
            type: "ok",
            data: serverTitle,
            change: { tags: ["Doc", "Flaky"] },
          });
        },
      }),
    });
    const api = createTanstackQueryUtils(client);
    const seen: string[] = [];
    let sendRename!: (title: string) => void;

    function Editor() {
      const doc = useQuery(api.doc.queryOptions({ retry: false }));
      useQuery(api.flaky.queryOptions({ retry: false }));
      const rename = useMutation({
        ...api.rename.mutationOptions(),
        scope: { id: "doc" },
      });
      const intents = useMutationState(pending({ rename: api.rename }));
      sendRename = (title) => rename.mutate({ title });
      // Absorbing presenter: last pending intent wins over server snapshot.
      const displayed = intents.reduce((cur, i) => i.input.title, doc.data ?? "");
      if (displayed && seen.at(-1) !== displayed) seen.push(displayed);
      return <span data-testid="title">{displayed}</span>;
    }

    await act(async () => {
      root.render(
        <StrictMode>
          <QueryClientProvider client={qc}>
            <Editor />
          </QueryClientProvider>
        </StrictMode>,
      );
    });
    await act(async () => {
      await tick(25);
    });
    expect(container.textContent).toBe("A");

    // 1. Lost-ack write + mixed fast-failing sibling read: slow healthy doc read keeps optimistic "B"
    //    visible with zero rollback flash to "A"!
    dropNextWrite = true;
    failFlaky = true;
    const docGate = Promise.withResolvers<Response>();
    slowDocGet = docGate;
    await act(async () => {
      sendRename("B");
      await tick(30);
    });
    expect(container.textContent).toBe("B");
    await act(async () => {
      docGate.resolve(json({ type: "ok", data: "B" }));
      await tick(25);
    });
    expect(container.textContent).toBe("B");
    expect(seen).toEqual(["A", "B"]);
    expect(qc.getQueryData(api.doc.queryKey())).toBe("B");

    // 2. Concurrent scoped edits apply in seq order without flashing back to "B" or "C".
    failFlaky = false;
    const writeGate = Promise.withResolvers<void>();
    slowWrite = writeGate;
    await act(async () => {
      sendRename("C");
      await tick(10);
    });
    expect(container.textContent).toBe("C");
    await act(async () => {
      sendRename("D");
      writeGate.resolve();
      await tick(40);
    });
    expect(container.textContent).toBe("D");
    expect(seen).toEqual(["A", "B", "C", "D"]);
    expect(serverTitle).toBe("D");
    expect(qc.getQueryData(api.doc.queryKey())).toBe("D");
    expect(qc.getMutationCache().findAll({ status: "pending" })).toHaveLength(0);
  });
});
