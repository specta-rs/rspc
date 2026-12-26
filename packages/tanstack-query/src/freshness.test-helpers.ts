import {
  type ChangeEvent,
  type ChangeFeedEvent,
  type ClientOptions,
  type ContextHeaderValue,
  createClient,
  type FetchLike,
  httpTransport,
  type MutationResult,
  type Procedures,
  type QueryResult,
  type RefreshedEntry,
  type SingleFlightOptions,
  type SubscriptionCapableTransport,
  type Transport,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { type DefaultOptions, type QueryCache, QueryClient } from "@tanstack/query-core";

import { freshness } from "./freshness";
import {
  MAX_GAP_RANGES,
  MAX_SCOPE_RING,
  MAX_SEEN_OLD_EPOCHS,
  type ScopeMachineState,
  type ScopePhase,
} from "./freshness-machine";
import { createTanstackQueryUtils } from "./index";

export const tick = (ms = 20) => new Promise((r) => setTimeout(r, ms));

/** Reusable procedure type matching `rspc::freshness::change_feed()`. */
export type ChangeFeedTestProcedure = {
  kind: "subscription";
  input: null;
  output: ChangeFeedEvent;
  error: never;
  resumable: true;
};

/** Format a protocol v3 resumable SSE frame for an in-router `change_feed()` event. */
export function feedSseFrame(ev: ChangeFeedEvent, id?: string): string {
  const eventId = id ?? (ev.type === "change" ? ev.event.rev : ev.rev);
  return `${eventId ? `id: ${eventId}\n` : ""}data: ${JSON.stringify({ type: "ok", data: ev })}\n\n`;
}

/** Minimal mock `Transport` factory eliminating repeated query/subscription/mutation stubs. */
export function mockTransport(handlers: {
  queryFresh: NonNullable<Transport["queryFresh"]>;
  mutation?: Transport["mutation"];
  subscription?: Transport["subscription"];
}): { transport: SubscriptionCapableTransport; emit: (ev: ChangeFeedEvent) => void } {
  let feedEmit: ((ev: ChangeFeedEvent) => void) | undefined;
  const transport: SubscriptionCapableTransport = {
    async query() {
      throw new Error("unused");
    },
    queryFresh: handlers.queryFresh,
    mutation:
      handlers.mutation ??
      (async (): Promise<MutationResult> => ({
        data: null,
        refreshed: [],
      })),
    subscription(path, input, opts) {
      feedEmit = opts?.onData;
      return (
        handlers.subscription?.(path, input, opts) ?? {
          unsubscribe() {
            feedEmit = undefined;
          },
        }
      );
    },
  };
  return { transport, emit: (ev) => feedEmit?.(ev) };
}

export const freshOk = (
  data: unknown,
  rev: string,
  tags: string[],
  etag: string,
  scope = "s1",
): QueryResult => ({ data, fresh: { scope, rev, tags, etag } });

export const pageOk = (cursor: number, rev: string, scope = "s1"): QueryResult =>
  freshOk({ items: [cursor], nextCursor: cursor + 1 }, rev, ["Todo"], `p${cursor}`, scope);

export const freshUnchanged = (
  rev: string,
  tags: string[],
  etag: string,
  scope = "s1",
): QueryResult => ({ unchanged: true, fresh: { scope, rev, tags, etag } });

export const changeEv = (
  from: string,
  rev: string,
  tags: string[] = [],
  evict: string[] = [],
  scope = "s1",
): ChangeEvent => ({ scope, from, rev, tags, evict });

export const mutOk = (
  change?: ChangeEvent,
  refreshed: RefreshedEntry[] = [],
  data: unknown = null,
): MutationResult => ({
  data,
  refreshed,
  ...(change ? { change } : {}),
});

export function setupFreshness<P extends Procedures>(
  transport: SubscriptionCapableTransport,
  opts?: {
    client?: Omit<ClientOptions<P, undefined, SubscriptionCapableTransport>, "transport">;
    utils?: Parameters<typeof createTanstackQueryUtils>[1] & {
      singleFlight?: boolean | SingleFlightOptions;
    };
    queries?: DefaultOptions["queries"];
    queryCache?: QueryCache;
  },
) {
  const client = createClient<P>({
    transport,
    ...opts?.client,
  } as ClientOptions<P, undefined, SubscriptionCapableTransport>);
  const { singleFlight, freshness: customFreshness, ...restUtils } = opts?.utils ?? {};
  const utils = createTanstackQueryUtils(client, {
    ...restUtils,
    freshness:
      customFreshness !== undefined
        ? customFreshness
        : freshness(singleFlight !== undefined ? { singleFlight } : undefined),
  });
  const qc = new QueryClient({
    ...(opts?.queryCache ? { queryCache: opts.queryCache } : {}),
    defaultOptions: {
      queries: { staleTime: Infinity, ...opts?.queries },
    },
  });
  return { client, utils, qc };
}

/** Runtime/formal structural invariant checker over `ScopePhase` or `ScopeMachineState` (test-only). */
export function assertScopeInvariants(
  input: ScopePhase | ScopeMachineState | undefined,
  currentEpochGen: number,
): void {
  if (!input) return;
  let state: ScopePhase | undefined;
  if ("phase" in input) {
    const ids = new Set<number>();
    for (const conn of input.connections) {
      if (
        ids.has(conn.id) ||
        conn.id < 0 ||
        conn.attempt < 0 ||
        conn.syncedEpochGen < 0 ||
        conn.syncedEpochGen > currentEpochGen
      ) {
        throw new Error("Invariant violation: invalid FeedConnection bounds");
      }
      ids.add(conn.id);
    }
    state = input.phase;
  } else {
    state = input;
  }
  if (!state) return;
  if (state.epochGen > currentEpochGen) {
    throw new Error(
      `Invariant violation: state.epochGen (${state.epochGen}) > currentEpochGen (${currentEpochGen})`,
    );
  }
  if (
    state.seenOldEpochs.includes(state.epoch) ||
    state.seenOldEpochs.length > MAX_SEEN_OLD_EPOCHS ||
    new Set(state.seenOldEpochs).size !== state.seenOldEpochs.length
  ) {
    throw new Error("Invariant violation: invalid seenOldEpochs");
  }
  if (state.kind === "unattached") {
    if (
      state.observedMinSeq < 0 ||
      state.observedMaxSeq < 0 ||
      state.observedMinSeq > state.observedMaxSeq ||
      (state.monitoredFromSeq !== undefined && state.monitoredFromSeq < 0)
    ) {
      throw new Error("Invariant violation: invalid unattached seq bounds");
    }
    return;
  }
  if (
    state.appliedSeq < 0 ||
    state.minCoveredSeq > state.appliedSeq ||
    state.ring.length > MAX_SCOPE_RING ||
    state.gapRanges.length > MAX_GAP_RANGES
  ) {
    throw new Error("Invariant violation: invalid attached bounds");
  }
  let prevSeq = -1;
  for (const item of state.ring) {
    if (item.epoch !== state.epoch || item.seq <= prevSeq || item.seq > state.appliedSeq) {
      throw new Error("Invariant violation: ring not strictly monotonic in epoch");
    }
    prevSeq = item.seq;
  }
  let prevGapTo = -1;
  for (const g of state.gapRanges) {
    if (g.from < 0 || g.from >= g.to || g.to > state.appliedSeq || g.from <= prevGapTo) {
      throw new Error(
        `Invariant violation: gapRanges invalid or unmerged (${g.from}, ${g.to}] vs prevTo=${prevGapTo}`,
      );
    }
    prevGapTo = g.to;
  }
}

export type LiveFeedTestProcedures = {
  changes: ChangeFeedTestProcedure & {
    context: { auth: ContextHeaderValue<"auth"> };
  };
  count: {
    kind: "query";
    input: null;
    output: number;
    error: string;
    context: { auth: ContextHeaderValue<"auth"> };
  };
};

export interface MockFeedStream {
  url: string;
  auth: string | null;
  lastEventId: string | null;
  send: (ev: ChangeFeedEvent, id?: string) => void;
  sendRaw: (chunk: string) => void;
  close: () => void;
  aborted: boolean;
}

export function createLiveFeedHarness() {
  const enc = new TextEncoder();
  const streams: MockFeedStream[] = [];
  let nextStatus = 200;
  const fetchMock: FetchLike = async (url, init) => {
    if (url.includes("/changes")) {
      if (nextStatus !== 200) return new Response("denied", { status: nextStatus });
      let ctrl!: ReadableStreamDefaultController<Uint8Array>;
      const rec: MockFeedStream = {
        url,
        auth: init?.headers?.get("authorization") ?? null,
        lastEventId: init?.headers?.get("last-event-id") ?? null,
        send: (ev, id) => ctrl.enqueue(enc.encode(feedSseFrame(ev, id))),
        sendRaw: (chunk) => ctrl.enqueue(enc.encode(chunk)),
        close: () => {
          try {
            ctrl.close();
          } catch {}
        },
        aborted: false,
      };
      const body = new ReadableStream<Uint8Array>({
        start(c) {
          ctrl = c;
          init?.signal?.addEventListener("abort", () => {
            rec.aborted = true;
            try {
              c.close();
            } catch {}
          });
        },
      });
      streams.push(rec);
      return new Response(body, { status: 200, headers: { "content-type": "text/event-stream" } });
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
  const client = createClient<LiveFeedTestProcedures>({
    contextHeaders: { auth: "authorization" },
    procedureContext: [
      [["changes"], [["auth", true]]],
      [["count"], [["auth", true]]],
    ],
    features: { freshness: true },
    transport: httpTransport({
      url: "http://test/rpc",
      fetch: fetchMock,
      subscriptions: subscriptions(),
    }),
  });
  return {
    client,
    streams,
    setNextStatus: (s: number) => {
      nextStatus = s;
    },
  };
}
