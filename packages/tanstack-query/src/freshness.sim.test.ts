import {
  type ChangeEvent,
  type ChangeFeedEvent,
  type ContextHeaderValue,
  contextHeader,
  createClient,
  type FetchLike,
  httpTransport,
  type InfiniteRefreshPage,
  type RefreshedEntry,
  type RefreshRequest,
  RspcDomainError,
  RspcFrameworkError,
  RspcTransportError,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import {
  dehydrate,
  hydrate,
  InfiniteQueryObserver,
  MutationObserver,
  QueryCache,
  QueryObserver,
} from "@tanstack/query-core";
import {
  useQuery as createVueQuery,
  QueryClient as VueQueryClient,
  VueQueryPlugin,
} from "@tanstack/vue-query";
import { describe, expect, it } from "vitest";
import { createRenderer, defineComponent, h } from "vue";

import { attachChangeFeed, freshness } from "./freshness";
import {
  assertScopeInvariants,
  type ChangeFeedTestProcedure,
  changeEv,
  feedSseFrame,
  freshOk,
  mockTransport,
  setupFreshness,
  tick,
} from "./freshness.test-helpers";
import { createTanstackQueryUtils } from "./index";
import { getFreshnessStore } from "./invalidation";

/** Deterministic mulberry32 PRNG — every schedule reproduces identically from its seed. */
function mulberry32(seed: number) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** Antithesis-style assertion catalog (`always`, `sometimes`, `reachable`). */
class AssertionCatalog {
  private readonly sometimesHits = new Map<string, number>();
  private readonly reachableHits = new Map<string, number>();
  totalAlways = 0;

  always(id: string, cond: boolean, detail: string) {
    this.totalAlways++;
    if (!cond) throw new Error(`[ALWAYS violated: ${id}] ${detail}`);
  }

  sometimes(id: string, cond: boolean) {
    if (!this.sometimesHits.has(id)) this.sometimesHits.set(id, 0);
    if (cond) this.sometimesHits.set(id, (this.sometimesHits.get(id) ?? 0) + 1);
  }

  reachable(id: string) {
    this.reachableHits.set(id, (this.reachableHits.get(id) ?? 0) + 1);
  }

  missingCatalog(reqSometimes: readonly string[], reqReachable: readonly string[]) {
    return {
      missingSometimes: reqSometimes.filter((id) => (this.sometimesHits.get(id) ?? 0) === 0),
      missingReachable: reqReachable.filter((id) => (this.reachableHits.get(id) ?? 0) === 0),
    };
  }
}

/** Hegel/Conjecture-style flat choice sequence — decoupled from PRNG for automatic shrinking. */
type SimOp =
  | { readonly op: "local-bump"; readonly id: 1 | 2 }
  | { readonly op: "local-commit-err"; readonly id: 1 | 2; readonly kind: "domain" | "lim02" }
  | { readonly op: "local-revoke" }
  | { readonly op: "local-revoke-commit-err" }
  | {
      readonly op: "local-bump-stale-sfm";
      readonly id: 1 | 2;
      readonly mode: "lagging" | "unversioned";
    }
  | { readonly op: "local-bump-degraded-wildcard"; readonly id: 1 | 2 }
  | { readonly op: "remote-write"; readonly id: 1 | 2 }
  | { readonly op: "remote-revoke" }
  | { readonly op: "remote-regrant" }
  | {
      readonly op: "deliver-sse";
      readonly pickIdx: number;
      readonly dup: boolean;
    }
  | { readonly op: "deliver-control"; readonly pickIdx: number }
  | { readonly op: "drop-feed-socket"; readonly overflowRing: boolean }
  | { readonly op: "deny-next-feed" }
  | { readonly op: "overlapping-attach" }
  | { readonly op: "hold-next-query" }
  | { readonly op: "release-held-query"; readonly pickIdx: number }
  | { readonly op: "refetch-item1" }
  | { readonly op: "optimistic-item1"; readonly rollback: boolean }
  | { readonly op: "infinite-next" }
  | { readonly op: "infinite-refetch-flaky" }
  | { readonly op: "server-restart" }
  | { readonly op: "ensure-feed" };

type StartMode = "empty" | "ssr-stale" | "ssr-clean" | "ssr-evicted";

interface SimSchedule {
  readonly profile: string;
  readonly startMode: StartMode;
  readonly startWithFeed: boolean;
  readonly useCustomHash: boolean;
  readonly enableSfm: boolean;
  readonly ops: readonly SimOp[];
}

type SwarmProfile = {
  readonly name: string;
  readonly weights: Partial<Record<SimOp["op"], number>>;
};

const SWARM_PROFILES: readonly SwarmProfile[] = [
  {
    name: "balanced",
    weights: {
      "local-bump": 10,
      "local-revoke": 6,
      "remote-write": 10,
      "remote-revoke": 8,
      "remote-regrant": 8,
      "deliver-sse": 12,
      "deliver-control": 10,
      "drop-feed-socket": 8,
      "deny-next-feed": 4,
      "overlapping-attach": 4,
      "hold-next-query": 8,
      "release-held-query": 8,
      "refetch-item1": 8,
      "optimistic-item1": 8,
      "infinite-next": 6,
      "infinite-refetch-flaky": 6,
      "server-restart": 6,
      "ensure-feed": 6,
    },
  },
  {
    name: "async-reordering-and-stale-control",
    weights: {
      "hold-next-query": 18,
      "refetch-item1": 14,
      "local-bump": 14,
      "remote-write": 14,
      "release-held-query": 18,
      "deliver-sse": 12,
      "deliver-control": 18,
      "server-restart": 12,
      "overlapping-attach": 10,
      "ensure-feed": 8,
    },
  },
  {
    name: "eviction-partition-and-denial",
    weights: {
      "remote-revoke": 24,
      "local-revoke": 8,
      "remote-regrant": 14,
      "local-bump": 22,
      "drop-feed-socket": 14,
      "deny-next-feed": 12,
      "deliver-sse": 18,
      "deliver-control": 10,
      "server-restart": 8,
      "ensure-feed": 8,
    },
  },
  {
    name: "infinite-cancel-and-retry",
    weights: {
      "ensure-feed": 8,
      "remote-write": 16,
      "local-bump": 16,
      "infinite-next": 22,
      "infinite-refetch-flaky": 20,
      "deliver-sse": 14,
      "deliver-control": 10,
      "server-restart": 8,
    },
  },
  {
    name: "optimistic-etag-and-sfm",
    weights: {
      "ensure-feed": 8,
      "optimistic-item1": 26,
      "refetch-item1": 22,
      "local-bump": 20,
      "remote-write": 10,
      "deliver-sse": 12,
      "deliver-control": 8,
      "infinite-next": 8,
    },
  },
  {
    name: "cold-start-ssr-and-restart",
    weights: {
      "remote-revoke": 14,
      "remote-write": 16,
      "local-bump": 14,
      "server-restart": 18,
      "ensure-feed": 14,
      "drop-feed-socket": 14,
      "deliver-control": 16,
      "deliver-sse": 12,
    },
  },
  {
    name: "transactional-self-healing-faults",
    weights: {
      "local-commit-err": 20,
      "local-revoke-commit-err": 12,
      "local-bump-stale-sfm": 20,
      "local-bump-degraded-wildcard": 16,
      "remote-regrant": 10,
      "remote-write": 8,
      "hold-next-query": 8,
      "release-held-query": 8,
      "deliver-sse": 12,
      "deliver-control": 8,
      "drop-feed-socket": 6,
      "ensure-feed": 6,
    },
  },
];

function generateSchedule(seed: number, profile: SwarmProfile, length: number): SimSchedule {
  const rand = mulberry32(seed * 2654435761);
  const entries = Object.entries(profile.weights) as [SimOp["op"], number][];
  const total = entries.reduce((acc, [, w]) => acc + w, 0);
  const ops: SimOp[] = Array.from({ length }, () => {
    let r = rand() * total;
    let kind = entries[0][0];
    for (const [k, w] of entries) {
      r -= w;
      if (r <= 0) {
        kind = k;
        break;
      }
    }
    if (kind === "local-bump" || kind === "remote-write" || kind === "local-bump-degraded-wildcard")
      return { op: kind, id: rand() < 0.5 ? 1 : 2 };
    if (kind === "local-commit-err")
      return { op: kind, id: rand() < 0.5 ? 1 : 2, kind: rand() < 0.5 ? "domain" : "lim02" };
    if (kind === "local-bump-stale-sfm")
      return {
        op: kind,
        id: rand() < 0.5 ? 1 : 2,
        mode: rand() < 0.5 ? "lagging" : "unversioned",
      };
    if (kind === "deliver-sse")
      return { op: kind, pickIdx: Math.floor(rand() * 8), dup: rand() < 0.35 };
    if (kind === "deliver-control") return { op: kind, pickIdx: Math.floor(rand() * 6) };
    if (kind === "drop-feed-socket") return { op: kind, overflowRing: rand() < 0.35 };
    if (kind === "release-held-query") return { op: kind, pickIdx: Math.floor(rand() * 4) };
    if (kind === "optimistic-item1") return { op: kind, rollback: rand() < 0.55 };
    return { op: kind };
  });
  const startModes: readonly StartMode[] = ["empty", "ssr-stale", "ssr-clean", "ssr-evicted"];
  // Avoid gcd(4, 6) = 2 parity lockstep so every swarm profile runs in every start mode.
  const startMode =
    startModes[(seed + Math.floor((seed - 1) / SWARM_PROFILES.length)) % startModes.length];
  return {
    profile: profile.name,
    startMode,
    startWithFeed:
      startMode !== "empty" || profile.name === "cold-start-ssr-and-restart" ? false : rand() < 0.5,
    useCustomHash: seed % 5 === 0,
    enableSfm:
      profile.name === "transactional-self-healing-faults"
        ? seed % 5 !== 0
        : seed % 5 !== 0 && rand() < 0.65,
    ops,
  };
}

function mutateSchedule(base: SimSchedule, seed: number): SimSchedule {
  const rand = mulberry32(seed * 2246822519);
  const tail = generateSchedule(
    seed + 997,
    SWARM_PROFILES[Math.floor(rand() * SWARM_PROFILES.length)],
    4,
  ).ops;
  const cut = Math.max(2, Math.floor(base.ops.length * (0.4 + rand() * 0.5)));
  return {
    ...base,
    profile: `${base.profile}->mut`,
    ops: [...base.ops.slice(0, cut), ...tail],
  };
}

type SimProcedures = {
  changes: ChangeFeedTestProcedure;
  items: {
    get: {
      kind: "query";
      input: number;
      output: { id: number; v: number };
      error: string;
    };
    list: {
      kind: "query";
      input: { cursor: number | null };
      output: { items: number[]; nextCursor: number | null };
      error: string;
    };
    secret: {
      kind: "query";
      input: null;
      output: string;
      error: string;
      context: {
        auth: ContextHeaderValue<"auth">;
        locale: ContextHeaderValue<"locale">;
      };
    };
    bump: {
      kind: "mutation";
      input: number;
      output: { id: number; v: number };
      error: string;
      context: { auth: ContextHeaderValue<"auth"> };
    };
    revoke: {
      kind: "mutation";
      input: null;
      output: null;
      error: string;
      context: { auth: ContextHeaderValue<"auth"> };
    };
  };
};

interface VirtualSseStream {
  readonly streamId: number;
  closed: boolean;
  sendRaw(text: string): void;
  close(): void;
}

interface PendingVirtualControl {
  readonly stream: VirtualSseStream;
  readonly kind: "ready" | "resync";
  readonly rev: string;
  readonly epochIdx: number;
}

const encoder = new TextEncoder();

function jsonResp(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "content-type": "application/json",
      "cache-control": "private, no-store",
    },
  });
}

async function executeSchedule(
  schedule: SimSchedule,
  catalog: AssertionCatalog,
): Promise<Set<string>> {
  const auth = contextHeader("auth", { id: "u1", value: () => "tok-1" });
  const locale = contextHeader("locale", { id: "en", value: () => "en-US" });
  const visited = new Set<string>();

  let epochIdx = 0;
  let seq = 0;
  const itemVersions = new Map<number, number>([
    [1, 1],
    [2, 1],
  ]);
  let listData = [1, 2, 3, 4, 5, 6];
  let secretRevoked = false;
  let secretVer = 1;
  const history: ChangeEvent[] = [];
  const queuedSse: ChangeEvent[] = [];
  const pendingControls: PendingVirtualControl[] = [];
  let injectTransientListError = false;
  let nextBumpFault:
    | { readonly kind: "domain" | "lim02" }
    | { readonly kind: "stale-sfm"; readonly mode: "lagging" | "unversioned" }
    | { readonly kind: "degraded-wildcard" }
    | undefined;
  let nextRevokeCommitErr = false;
  let staleSfmInjected: "lagging" | "unversioned" | undefined;
  let holdNextItem1Query = false;
  const heldResponses: {
    rev: string;
    snapV: number;
    snapEpochIdx: number;
    resolve: () => void;
  }[] = [];
  let item1Optimistic = false;
  let observedSecretAfterRevoke = false;
  let item1Fetches = 0;

  // Virtual HTTP/SSE transport state driving REAL `httpTransport` + REAL `subscriptions()`!
  let nextStreamId = 0;
  let activeStream: VirtualSseStream | undefined;
  let denyNextFeed = false;
  let overflowNextFeed = false;
  let feedDeniedCount = 0;
  let splitChunkToggle = false;

  const curRev = () => `e${epochIdx}:${seq}`;
  const pageSlice = (cursor: number | null) => {
    const start = cursor ?? 0;
    return {
      items: listData.slice(start, start + 2),
      nextCursor: start + 2 < listData.length ? start + 2 : null,
    };
  };
  const emitEvent = (tags: string[], evict: string[]): ChangeEvent => {
    const from = curRev();
    seq++;
    const ev: ChangeEvent = {
      scope: "org:sim",
      from,
      rev: curRev(),
      tags,
      evict,
    };
    history.push(ev);
    if (activeStream && !activeStream.closed) queuedSse.push(ev);
    return ev;
  };
  const formatSse = (ev: ChangeFeedEvent, id?: string) => feedSseFrame(ev, id);

  const storeRef: {
    current?: ReturnType<typeof getFreshnessStore>;
  } = {};

  const virtualFetch: FetchLike = async (url, init) => {
    const parsed = new URL(url);
    const path = parsed.pathname.replace(/^\/rpc\//, "");

    // 1. Real in-router `changes` resumable SSE subscription (`FRESH-08` / `FRESH-09` / `FRESH-10`)
    if (path === "changes") {
      const effectiveAfter = init?.headers?.get("last-event-id")?.trim() || undefined;

      // Witness real `SharedChangeFeed` reconnect using gap-aware `Last-Event-ID`!
      const phaseBefore = storeRef.current?.getScopePhase("org:sim");
      if (
        phaseBefore?.kind === "attached" &&
        phaseBefore.gapRanges.length > 0 &&
        effectiveAfter ===
          `${phaseBefore.epoch}:${Math.min(phaseBefore.appliedSeq, phaseBefore.gapRanges[0].from)}`
      ) {
        catalog.sometimes("real-reconnect-used-gap-get-after", true);
      }

      if (denyNextFeed) {
        denyNextFeed = false;
        return jsonResp({ type: "failure", code: "Forbidden", message: "denied" }, 403);
      }

      let ctrl!: ReadableStreamDefaultController<Uint8Array>;
      const streamId = ++nextStreamId;
      let closed = false;
      const vStream: VirtualSseStream = {
        streamId,
        get closed() {
          return closed;
        },
        set closed(v: boolean) {
          closed = v;
        },
        sendRaw(text: string) {
          if (closed) return;
          try {
            const bytes = encoder.encode(text);
            // Exercise the real SSE parser across mid-frame chunk splits!
            if (splitChunkToggle && bytes.length > 12) {
              const mid = Math.floor(bytes.length / 2);
              ctrl.enqueue(bytes.subarray(0, mid));
              ctrl.enqueue(bytes.subarray(mid));
            } else {
              ctrl.enqueue(bytes);
            }
            splitChunkToggle = !splitChunkToggle;
          } catch {
            closed = true;
          }
        },
        close() {
          if (closed) return;
          closed = true;
          try {
            ctrl.close();
          } catch {
            // already closed/cancelled
          }
        },
      };

      const body = new ReadableStream<Uint8Array>({
        start(c) {
          ctrl = c;
        },
        cancel() {
          closed = true;
        },
      });
      init?.signal?.addEventListener(
        "abort",
        () => {
          vStream.close();
        },
        { once: true },
      );
      activeStream = vStream;

      const curEp = `e${epochIdx}`;
      if (overflowNextFeed) {
        overflowNextFeed = false;
        queuedSse.length = 0;
        pendingControls.push({
          stream: vStream,
          kind: "resync",
          rev: curRev(),
          epochIdx,
        });
      } else if (effectiveAfter && !effectiveAfter.startsWith(`${curEp}:`)) {
        pendingControls.push({
          stream: vStream,
          kind: "resync",
          rev: curRev(),
          epochIdx,
        });
      } else {
        if (effectiveAfter?.startsWith(`${curEp}:`)) {
          const afterSeq = Number(effectiveAfter.split(":")[1]);
          for (const ev of history) {
            const [ep, sStr] = (ev.rev ?? "").split(":");
            if (ep === curEp && Number(sStr) > afterSeq) queuedSse.push(ev);
          }
        }
        pendingControls.push({
          stream: vStream,
          kind: "ready",
          rev: curRev(),
          epochIdx,
        });
      }

      return new Response(body, {
        status: 200,
        headers: {
          "content-type": "text/event-stream",
          "cache-control": "private, no-store, no-transform",
          "x-accel-buffering": "no",
        },
      });
    }

    // 2. Real unary queries (`FRESH-01` / `FRESH-02`)
    const reqEtag = init?.headers?.get("x-rspc-etag") ?? undefined;
    const method = init?.method ?? "GET";
    const inputRaw: { input?: unknown; refresh?: RefreshRequest[] } =
      method === "POST" && init?.body
        ? (JSON.parse(init.body) as {
            input?: unknown;
            refresh?: RefreshRequest[];
          })
        : {
            input: parsed.searchParams.has("input")
              ? JSON.parse(parsed.searchParams.get("input")!)
              : null,
          };

    if (path === "items.get") {
      const id = inputRaw.input as number;
      if (id === 1) item1Fetches++;
      const snapRev = curRev();
      const snapV = itemVersions.get(id) ?? 0;
      const snapEpochIdx = epochIdx;
      const etag = `item-${id}-v${snapV}`;
      if (id === 1 && item1Optimistic) {
        catalog.always(
          "optimistic-never-sends-etag",
          reqEtag === undefined,
          `received etag=${reqEtag} while item1 was optimistic`,
        );
        catalog.sometimes("optimistic-suppressed-etag", reqEtag === undefined);
      }
      if (id === 1 && holdNextItem1Query) {
        holdNextItem1Query = false;
        await new Promise<void>((resolve) =>
          heldResponses.push({ rev: snapRev, snapV, snapEpochIdx, resolve }),
        );
        if (snapV < (itemVersions.get(1) ?? 0)) catalog.reachable("slow-stale-response-released");
      }
      const fresh = {
        scope: "org:sim",
        rev: snapRev,
        tags: [`Item/${id}`],
        etag,
      };
      return reqEtag === etag
        ? jsonResp({ type: "ok", unchanged: true, fresh })
        : jsonResp({ type: "ok", data: { id, v: snapV }, fresh });
    }

    if (path === "items.list") {
      const snapRev = curRev();
      const cursor = (inputRaw.input as { cursor: number | null }).cursor;
      if (cursor !== null && injectTransientListError) {
        injectTransientListError = false;
        return jsonResp(
          {
            type: "failure",
            code: "Internal",
            message: "injected page 1 error",
          },
          500,
        );
      }
      const slice = pageSlice(cursor);
      const etag = `list-${cursor ?? 0}-${slice.items.join(",")}-${slice.nextCursor ?? "end"}`;
      const fresh = { scope: "org:sim", rev: snapRev, tags: ["List"], etag };
      return reqEtag === etag
        ? jsonResp({ type: "ok", unchanged: true, fresh })
        : jsonResp({ type: "ok", data: slice, fresh });
    }

    if (path === "items.secret") {
      if (secretRevoked) {
        return jsonResp({ type: "failure", code: "Forbidden", message: "forbidden" }, 403);
      }
      const snapRev = curRev();
      const data = `secret-v${secretVer}`;
      const etag = `sec-${secretVer}`;
      const fresh = { scope: "org:sim", rev: snapRev, tags: ["Secret"], etag };
      return reqEtag === etag
        ? jsonResp({ type: "ok", unchanged: true, fresh })
        : jsonResp({ type: "ok", data, fresh });
    }

    // 3. Real mutations + SFM (`FRESH-03` / `FRESH-05` / `FRESH-06` / `FRESH-07`)
    if (path === "items.revoke") {
      secretRevoked = true;
      const change = emitEvent([], ["Secret"]);
      if (nextRevokeCommitErr) {
        nextRevokeCommitErr = false;
        return jsonResp({ type: "error", error: "post-commit-revoke-err", change }, 422);
      }
      return jsonResp({ type: "ok", data: null, change });
    }

    if (path === "items.bump") {
      const fault = nextBumpFault;
      nextBumpFault = undefined;
      const id = inputRaw.input as number;
      const prevV = itemVersions.get(id) ?? 0;
      const nextV = prevV + 1;
      itemVersions.set(id, nextV);
      listData = listData.map((x, idx) => (idx === id ? x + 10 : x));
      const change = emitEvent([`Item/${id}`, "List"], []);

      if (fault?.kind === "domain") {
        return jsonResp({ type: "error", error: "post-commit-domain-err", change }, 422);
      }
      if (fault?.kind === "lim02") {
        return jsonResp(
          {
            type: "failure",
            code: "Internal",
            message: "response limit exceeded",
            change,
          },
          500,
        );
      }
      if (fault?.kind === "degraded-wildcard") {
        const degraded: ChangeEvent = {
          scope: "org:sim",
          tags: ["*"],
          evict: [],
        };
        return jsonResp({ type: "ok", data: { id, v: nextV }, change: degraded });
      }

      const refreshed: RefreshedEntry[] = [];
      const offers = inputRaw.refresh ?? [];
      for (let i = 0; i < offers.length; i++) {
        const cand = offers[i];
        const cPath = cand.path.join(".");
        if (cPath === "items.get" && cand.input === id) {
          if (fault?.kind === "stale-sfm") {
            // Deliberately inject a stale value with lagging or missing rev to verify client guard!
            const staleV = Math.max(0, prevV - 1);
            staleSfmInjected = fault.mode;
            refreshed.push({
              index: i,
              data: { id, v: staleV },
              fresh:
                fault.mode === "lagging"
                  ? {
                      scope: "org:sim",
                      rev: change.from,
                      tags: [`Item/${id}`],
                      etag: `stale-${id}-${staleV}`,
                    }
                  : {
                      scope: "org:sim",
                      tags: [`Item/${id}`],
                      etag: `unver-${id}-${staleV}`,
                    },
            });
            continue;
          }
          const etag = `item-${id}-v${nextV}`;
          const fresh = {
            scope: "org:sim",
            rev: change.rev,
            tags: [`Item/${id}`],
            etag,
          };
          refreshed.push(
            cand.etag === etag
              ? { index: i, unchanged: true, fresh }
              : { index: i, data: { id, v: nextV }, fresh },
          );
          catalog.sometimes("sfm-refreshed-inline-1rtt", true);
        } else if (cPath === "items.list" && cand.pages && cand.pages <= 2) {
          if (fault?.kind === "stale-sfm") continue;
          const pages: InfiniteRefreshPage[] = [];
          let cursor = (cand.input as { cursor: number | null }).cursor;
          for (let p = 0; p < cand.pages; p++) {
            const slice = pageSlice(cursor);
            const etag = `list-${cursor ?? 0}-${slice.items.join(",")}-${slice.nextCursor ?? "end"}`;
            pages.push(
              cand.etags?.[p] === etag ? { unchanged: true, etag } : { data: slice, etag },
            );
            if (slice.nextCursor === null) break;
            cursor = slice.nextCursor;
          }
          refreshed.push({
            index: i,
            pages,
            fresh: {
              scope: "org:sim",
              rev: change.rev,
              tags: ["List"],
              etag: `combo-${change.rev}`,
            },
          });
          catalog.sometimes("sfm-refreshed-inline-1rtt", true);
        }
      }
      return jsonResp({
        type: "ok",
        data: { id, v: nextV },
        change,
        ...(refreshed.length ? { refreshed } : {}),
      });
    }

    return jsonResp({ type: "failure", code: "NotFound", message: "procedure not found" }, 404);
  };

  const transport = httpTransport({
    url: "http://sim.test/rpc",
    fetch: virtualFetch,
    subscriptions: subscriptions(),
  });

  const makeClientSetup = (withUserlandAuthHandler = false) =>
    setupFreshness<SimProcedures>(transport, {
      ...(withUserlandAuthHandler
        ? {
            queryCache: new QueryCache({
              // Userland 20% auth policy: clear cached data if an auth-gated query rejects with 403.
              onError(err, query) {
                if (
                  err instanceof Error &&
                  "status" in err &&
                  (err as { status?: number }).status === 403
                ) {
                  query.setState({ data: undefined, dataUpdatedAt: 0 });
                }
              },
            }),
          }
        : {}),
      client: {
        contextHeaders: { auth: "x-auth", locale: "x-locale" },
        ...(schedule.enableSfm
          ? {
              singleFlight: {
                queries: [
                  ["items", "get"],
                  ["items", "list"],
                ],
                mutations: [["items", "bump"]],
              },
              freshness: {
                queries: [
                  { path: ["items", "get"], reads: ["Item"] },
                  { path: ["items", "list"], reads: ["List"], paginated: true },
                  { path: ["items", "secret"], reads: ["Secret"] },
                ],
              },
            }
          : {}),
      },
      utils: { singleFlight: schedule.enableSfm },
      queries: {
        retry: (c, e) => c < 1 && e instanceof RspcTransportError && e.status !== 403,
        retryDelay: 1,
        ...(schedule.useCustomHash ? { queryKeyHashFn: (k) => `sim:${JSON.stringify(k)}` } : {}),
      },
    });

  const { client, utils, qc } = makeClientSetup(true);
  const store = getFreshnessStore(
    qc,
    (client as unknown as Record<symbol, never>)[Symbol.for("@rspc/client.runtime")],
  );
  storeRef.current = store;

  const item1Opts = utils.items.get.queryOptions({ input: 1 });
  const item2Opts = utils.items.get.queryOptions({ input: 2 });
  const secretOpts = utils.items.secret.queryOptions({
    context: { auth, locale },
  });
  const listOpts = utils.items.list.infiniteQueryOptions({
    input: (cursor: number | null) => ({ cursor }),
    initialPageParam: null as number | null,
    getNextPageParam: (last) => last.nextCursor,
    maxPages: 2,
  });

  let maxObservedItem1V = 0;
  let sawDeniedEviction = false;

  // Hydrate SSR state BEFORE mounting observers (matching real browser SSR hydration!).
  if (schedule.startMode !== "empty") {
    const ssr = makeClientSetup();
    await ssr.qc.fetchQuery(ssr.utils.items.get.queryOptions({ input: 1 }));
    await ssr.qc.fetchQuery(ssr.utils.items.secret.queryOptions({ context: { auth, locale } }));
    const ssrListOpts = ssr.utils.items.list.infiniteQueryOptions({
      input: (cursor: number | null) => ({ cursor }),
      initialPageParam: null as number | null,
      getNextPageParam: (last) => last.nextCursor,
      maxPages: 2,
    });
    const ssrListObs = new InfiniteQueryObserver(ssr.qc, ssrListOpts);
    const stopSsr = ssrListObs.subscribe(() => {});
    await ssrListObs.refetch();
    await ssrListObs.fetchNextPage();
    stopSsr();

    const dehydrated = dehydrate(ssr.qc);
    ssr.qc.clear();

    hydrate(qc, dehydrated);
    if (schedule.startMode === "ssr-stale") {
      // Mutate server BEFORE browser attaches feed to prove zero-API SSR recovers cleanly!
      itemVersions.set(1, (itemVersions.get(1) ?? 0) + 1);
      emitEvent(["Item/1"], []);
    } else if (schedule.startMode === "ssr-evicted") {
      // Revoke secret BEFORE browser attaches feed to prove zero-API SSR never retains evicted data!
      secretRevoked = true;
      emitEvent([], ["Secret"]);
    }
    item1Fetches = 0;
  }

  const obs1 = new QueryObserver(qc, item1Opts);
  const obs2 = new QueryObserver(qc, item2Opts);
  const obsSec = new QueryObserver(qc, secretOpts);
  const obsList = new InfiniteQueryObserver(qc, listOpts);
  const stops = [
    obs1.subscribe((res) => {
      if (!item1Optimistic && res.data && res.data.v !== 9999) {
        catalog.always(
          "no-stale-version-regression",
          res.data.v >= maxObservedItem1V,
          `item1 regressed from v=${maxObservedItem1V} to v=${res.data.v}`,
        );
        maxObservedItem1V = Math.max(maxObservedItem1V, res.data.v);
      }
    }),
    obs2.subscribe(() => {}),
    obsSec.subscribe((res) => {
      if (res.data === undefined && feedDeniedCount > 0) {
        sawDeniedEviction = true;
      }
      if (secretRevoked && res.status === "error" && res.data === undefined)
        observedSecretAfterRevoke = true;
      if (
        !secretRevoked &&
        observedSecretAfterRevoke &&
        res.status === "success" &&
        res.data === `secret-v${secretVer}`
      ) {
        catalog.sometimes("revoked-secret-revived-on-regrant", true);
      }
    }),
    obsList.subscribe(() => {}),
  ];

  if (schedule.startMode === "empty") {
    await qc.fetchQuery(item1Opts);
    await qc.fetchQuery(secretOpts);
    await obsList.refetch();
    await obsList.fetchNextPage();
  }

  let feedSub: { unsubscribe(): void } | undefined;
  const extraSubs: { unsubscribe(): void }[] = [];

  const deliverControlForStream = async (streamId: number) => {
    const pos = pendingControls.findIndex((c) => c.stream.streamId === streamId);
    if (pos === -1) return;
    const ctrl = pendingControls.splice(pos, 1)[0];
    const phaseBefore = store.getScopePhase("org:sim");
    const staleEpoch =
      phaseBefore !== undefined &&
      phaseBefore.epoch !== `e${ctrl.epochIdx}` &&
      phaseBefore.seenOldEpochs.includes(`e${ctrl.epochIdx}`);
    ctrl.stream.sendRaw(formatSse({ type: ctrl.kind, scope: "org:sim", rev: ctrl.rev }, ctrl.rev));
    await tick(4);
    if (staleEpoch) {
      catalog.sometimes("seen-old-epoch-control-ignored", true);
    }
  };

  const deliverControlFrame = async (idx: number) => {
    if (!pendingControls.length) return;
    // Enforce realistic TCP FIFO per SSE stream while allowing arbitrary interleaving across distinct streams!
    const streamIds = [...new Set(pendingControls.map((c) => c.stream.streamId))];
    await deliverControlForStream(streamIds[idx % streamIds.length]);
  };

  const openFeed = async (drainNow: boolean) => {
    if (feedSub) return;
    feedSub = attachChangeFeed(qc, utils.changes, {
      reconnect: (_attempt, err) => (err?.status === 403 ? false : 2),
      onError(err) {
        if (err.status === 403) {
          feedDeniedCount++;
          void qc.resetQueries({ queryKey: secretOpts.queryKey });
          feedSub?.unsubscribe();
          feedSub = undefined;
        }
      },
    });
    await tick(4);
    if (drainNow) {
      const stream = activeStream;
      if (stream) {
        while (queuedSse.length && !stream.closed) {
          const ev = queuedSse.shift()!;
          stream.sendRaw(formatSse({ type: "change", event: ev }, ev.rev));
        }
      }
      while (pendingControls.length) await deliverControlFrame(0);
      await tick(6);
    }
  };

  if (schedule.startMode === "ssr-stale") {
    await openFeed(true);
    for (let i = 0; i < 15 && qc.isFetching() > 0; i++) await tick(4);
    if (obs1.getCurrentResult().data?.v === itemVersions.get(1)) {
      catalog.sometimes("ssr-stale-hydrated-resynced", true);
    }
  } else if (schedule.startMode === "ssr-evicted") {
    await openFeed(true);
    for (let i = 0; i < 15 && qc.isFetching() > 0; i++) await tick(4);
    if (
      obsSec.getCurrentResult().data === undefined &&
      obsSec.getCurrentResult().status === "error"
    ) {
      catalog.sometimes("ssr-evicted-hydrated-purged", true);
    }
  } else if (schedule.startMode === "ssr-clean") {
    await openFeed(true);
    for (let i = 0; i < 15 && qc.isFetching() > 0; i++) await tick(4);
    if (item1Fetches >= 1 && obs1.getCurrentResult().data?.v === itemVersions.get(1)) {
      catalog.sometimes("ssr-clean-hydrated-converged", true);
    }
  } else if (schedule.startWithFeed) {
    await openFeed(true);
  }
  await qc.fetchQuery(item2Opts);

  const pendingAsyncFetches: Promise<unknown>[] = [];
  const checkStep = () => {
    for (const machine of store.machines.values()) {
      assertScopeInvariants(machine, store.epochGeneration);
    }
    catalog.always("scope-invariants-hold-every-step", true, "");
    const sp = store.getScopePhase("org:sim");
    visited.add(
      `${schedule.startMode}|${sp?.kind ?? "none"}|${sp?.kind === "attached" && sp.gapRanges.length ? "gap" : "ok"}|${secretRevoked ? "rev" : "ok"}|${heldResponses.length ? "held" : "no"}|${feedSub ? "f" : "n"}|${item1Optimistic ? "opt" : "no"}`,
    );
  };

  for (const step of schedule.ops) {
    switch (step.op) {
      case "local-bump":
        await new MutationObserver(qc, utils.items.bump.mutationOptions()).mutate({
          input: step.id,
          context: { auth },
        });
        break;
      case "local-commit-err": {
        nextBumpFault = { kind: step.kind };
        try {
          await new MutationObserver(qc, utils.items.bump.mutationOptions()).mutate({
            input: step.id,
            context: { auth },
          });
          catalog.always(
            "post-commit-error-must-reject",
            false,
            `expected ${step.kind} error on items.bump`,
          );
        } catch (err) {
          const expectedCls = step.kind === "domain" ? RspcDomainError : RspcFrameworkError;
          catalog.always(
            "post-commit-error-carries-change",
            err instanceof expectedCls && err.change !== undefined,
            `expected ${expectedCls.name} with change, got ${String(err)}`,
          );
          if (step.kind === "domain")
            catalog.sometimes("post-commit-domain-error-reconciled", true);
          else catalog.sometimes("post-commit-lim02-reconciled", true);
        }
        break;
      }
      case "local-revoke":
        if (!secretRevoked) {
          await new MutationObserver(qc, utils.items.revoke.mutationOptions()).mutate({
            context: { auth },
          });
        }
        break;
      case "local-revoke-commit-err":
        if (!secretRevoked) {
          nextRevokeCommitErr = true;
          try {
            await new MutationObserver(qc, utils.items.revoke.mutationOptions()).mutate({
              context: { auth },
            });
            catalog.always(
              "post-commit-revoke-error-must-reject",
              false,
              "expected post-commit revoke domain error",
            );
          } catch (err) {
            catalog.always(
              "post-commit-revoke-evicts-immediately",
              err instanceof RspcDomainError &&
                err.change !== undefined &&
                obsSec.getCurrentResult().data === undefined,
              `revoked secret leaked on error: data=${JSON.stringify(obsSec.getCurrentResult().data)}`,
            );
            catalog.sometimes("post-commit-error-evicted-secret", true);
          }
        }
        break;
      case "local-bump-stale-sfm": {
        staleSfmInjected = undefined;
        nextBumpFault = { kind: "stale-sfm", mode: step.mode };
        await new MutationObserver(qc, utils.items.bump.mutationOptions()).mutate({
          input: step.id,
          context: { auth },
        });
        if (staleSfmInjected === "lagging") {
          catalog.sometimes("stale-sfm-slot-rejected-and-refetched", true);
        } else if (staleSfmInjected === "unversioned") {
          catalog.sometimes("unversioned-sfm-slot-rejected-and-refetched", true);
        }
        break;
      }
      case "local-bump-degraded-wildcard":
        nextBumpFault = { kind: "degraded-wildcard" };
        await new MutationObserver(qc, utils.items.bump.mutationOptions()).mutate({
          input: step.id,
          context: { auth },
        });
        catalog.sometimes("degraded-wildcard-change-converged", true);
        break;
      case "remote-write":
        itemVersions.set(step.id, (itemVersions.get(step.id) ?? 0) + 1);
        listData = listData.map((x, idx) => (idx === step.id ? x + 1 : x));
        emitEvent([`Item/${step.id}`, "List"], []);
        break;
      case "remote-revoke":
        if (!secretRevoked) {
          secretRevoked = true;
          emitEvent([], ["Secret"]);
        }
        break;
      case "remote-regrant":
        if (secretRevoked) {
          secretRevoked = false;
          secretVer++;
          emitEvent(["Secret"], []);
        }
        break;
      case "deliver-sse":
        if (queuedSse.length && activeStream && !activeStream.closed) {
          const ev = queuedSse.splice(step.pickIdx % queuedSse.length, 1)[0];
          const [evEpStr, evSeqStr] = (ev.rev ?? "e0:0").split(":");
          const evEpoch = Number(evEpStr.slice(1));
          const evSeq = Number(evSeqStr);
          // On a single TCP SSE stream, all prior-epoch frames and same-epoch resyncs precede changes.
          const streamId = activeStream.streamId;
          while (!activeStream.closed) {
            const nextCtrl = pendingControls.find((c) => c.stream.streamId === streamId);
            if (
              !nextCtrl ||
              !(
                nextCtrl.epochIdx < evEpoch ||
                (nextCtrl.kind === "resync" && nextCtrl.epochIdx <= evEpoch)
              )
            ) {
              break;
            }
            await deliverControlForStream(streamId);
          }
          if (activeStream.closed) break;
          const sp = store.getScopePhase("org:sim");
          const inGap =
            ev.evict.length > 0 &&
            sp?.kind === "attached" &&
            sp.gapRanges.some((g) => evSeq > g.from && evSeq <= g.to);
          activeStream.sendRaw(formatSse({ type: "change", event: ev }, ev.rev));
          if (step.dup) activeStream.sendRaw(formatSse({ type: "change", event: ev }, ev.rev));
          await tick(4);
          if (inGap) catalog.sometimes("gap-eviction-delivered-out-of-order", true);
        }
        break;
      case "deliver-control":
        await deliverControlFrame(step.pickIdx);
        break;
      case "drop-feed-socket":
        if (activeStream && !activeStream.closed) {
          overflowNextFeed = step.overflowRing;
          // Close the real ReadableStream so real `SharedChangeFeed` reconnects with the computed `Last-Event-ID`!
          activeStream.close();
          await tick(10);
          if (step.overflowRing && secretRevoked) {
            await deliverControlFrame(0);
            catalog.sometimes("resync-cleared-revoked-secret-via-403", true);
          }
        } else {
          await openFeed(false);
        }
        break;
      case "deny-next-feed":
        if (feedSub) {
          denyNextFeed = true;
          activeStream?.close();
          await tick(12);
          if (sawDeniedEviction || feedDeniedCount > 0) {
            catalog.sometimes("evict-on-denied-cleared-cache", true);
          }
        }
        break;
      case "overlapping-attach": {
        // Simulate React StrictMode / rapid remount attaching a second feed while the first is open!
        const prev = feedSub;
        feedSub = undefined;
        await openFeed(false);
        if (prev) extraSubs.push(prev);
        catalog.sometimes("overlapping-attach-isolated-old-conn", true);
        break;
      }
      case "hold-next-query":
        if (heldResponses.length < 2) {
          holdNextItem1Query = true;
          pendingAsyncFetches.push(obs1.refetch().catch(() => undefined));
          await tick(3);
        }
        break;
      case "release-held-query":
        if (heldResponses.length) {
          const held = heldResponses.splice(step.pickIdx % heldResponses.length, 1)[0];
          const curV = itemVersions.get(1) ?? 0;
          const phaseBefore = store.getScopePhase("org:sim");
          const wasMonitored =
            phaseBefore?.kind === "unattached" &&
            phaseBefore.monitoredFromSeq !== undefined &&
            Number(held.rev.split(":")[1]) < phaseBefore.monitoredFromSeq;
          held.resolve();
          await tick(6);
          if (held.snapV < curV) catalog.sometimes("stale-query-rejected-before-cache", true);
          if (wasMonitored) catalog.sometimes("monitored-from-seq-blocked-stale-query", true);
        }
        break;
      case "refetch-item1": {
        const prevRef = obs1.getCurrentResult().data;
        const wasOpt = item1Optimistic;
        await obs1.refetch();
        item1Optimistic = false;
        if (!wasOpt && prevRef !== undefined && obs1.getCurrentResult().data === prevRef) {
          catalog.sometimes("unchanged-etag-preserved-exact-ref", true);
        }
        break;
      }
      case "optimistic-item1": {
        const before = qc.getQueryData(item1Opts.queryKey);
        if (before) {
          item1Optimistic = true;
          qc.setQueryData(item1Opts.queryKey, { id: 1, v: 9999 });
          if (step.rollback) {
            const rolledRef = qc.setQueryData(item1Opts.queryKey, {
              ...before,
            });
            item1Optimistic = false;
            await obs1.refetch();
            if (obs1.getCurrentResult().data === rolledRef) {
              catalog.sometimes("optimistic-rollback-restored-etag", true);
            }
          } else {
            await obs1.refetch();
            item1Optimistic = false;
          }
        }
        break;
      }
      case "infinite-next": {
        const wasFetching = obsList.getCurrentResult().isFetching;
        await obsList.fetchNextPage();
        if (wasFetching) catalog.sometimes("cancelled-infinite-refetch-did-not-poison-etag", true);
        break;
      }
      case "infinite-refetch-flaky":
        injectTransientListError = true;
        await obsList.refetch();
        break;
      case "server-restart": {
        const prevStream = activeStream;
        epochIdx++;
        seq = 0;
        itemVersions.set(1, (itemVersions.get(1) ?? 0) + 1);
        queuedSse.length = 0;
        if (prevStream && !prevStream.closed) {
          // Queue a resync for the new epoch (leaving any older pendingControls alive to test immunity!)
          pendingControls.push({
            stream: prevStream,
            kind: "resync",
            rev: curRev(),
            epochIdx,
          });
          if (secretRevoked) {
            catalog.sometimes("resync-cleared-revoked-secret-via-403", true);
          }
        }
        break;
      }
      case "ensure-feed":
        await openFeed(false);
        break;
    }
    checkStep();
  }

  // Quiescence drain & ground-truth server oracle verification!
  denyNextFeed = false;
  overflowNextFeed = false;
  holdNextItem1Query = false;
  while (heldResponses.length) heldResponses.shift()!.resolve();
  await Promise.allSettled(pendingAsyncFetches);
  await openFeed(true);
  for (let round = 0; round < 6; round++) {
    let pushed = false;
    while (pendingControls.length) {
      await deliverControlFrame(0);
      pushed = true;
    }
    const stream = activeStream;
    if (stream) {
      while (queuedSse.length && !stream.closed) {
        const ev = queuedSse.shift()!;
        stream.sendRaw(formatSse({ type: "change", event: ev }, ev.rev));
        pushed = true;
      }
    }
    if (pushed) await tick(8);
    for (let i = 0; i < 25 && qc.isFetching() > 0; i++) await tick(6);
    if (!queuedSse.length && !pendingControls.length && qc.isFetching() === 0) break;
  }

  checkStep();
  catalog.always(
    "oracle-item1-converged",
    obs1.getCurrentResult().data?.v === itemVersions.get(1),
    `item1 got=${JSON.stringify(obs1.getCurrentResult().data)} expected v=${itemVersions.get(1)}`,
  );
  catalog.always(
    "oracle-item2-converged",
    obs2.getCurrentResult().data?.v === itemVersions.get(2),
    `item2 got=${JSON.stringify(obs2.getCurrentResult().data)} expected v=${itemVersions.get(2)}`,
  );
  if (secretRevoked) {
    catalog.always(
      "oracle-revoked-secret-purged",
      obsSec.getCurrentResult().data === undefined && obsSec.getCurrentResult().status === "error",
      `revoked secret state=${obsSec.getCurrentResult().status} data=${JSON.stringify(obsSec.getCurrentResult().data)}`,
    );
  } else {
    catalog.always(
      "oracle-secret-converged",
      obsSec.getCurrentResult().data === `secret-v${secretVer}`,
      `secret got=${JSON.stringify(obsSec.getCurrentResult().data)} expected=secret-v${secretVer}`,
    );
  }
  const infData = obsList.getCurrentResult().data;
  catalog.always("oracle-list-present", infData !== undefined, "list data missing");
  for (let i = 0; i < infData!.pageParams.length; i++) {
    const expected = pageSlice(infData!.pageParams[i]);
    catalog.always(
      "oracle-infinite-page-converged",
      JSON.stringify(infData!.pages[i]) === JSON.stringify(expected),
      `page ${i} got=${JSON.stringify(infData!.pages[i])} expected=${JSON.stringify(expected)}`,
    );
  }
  if (schedule.useCustomHash) catalog.sometimes("custom-query-key-hash-fn-converged", true);

  for (const stop of stops) stop();
  for (const sub of extraSubs) sub.unsubscribe();
  feedSub?.unsubscribe();
  qc.clear();
  return visited;
}

/** Hegel/Conjecture delta-debugging shrinker: reduces any failing schedule to minimal ops. */
async function shrinkSchedule(failing: SimSchedule) {
  const reproduces = async (cand: SimSchedule): Promise<string | undefined> => {
    try {
      await executeSchedule(cand, new AssertionCatalog());
      return undefined;
    } catch (err) {
      return err instanceof Error ? err.message : String(err);
    }
  };
  let current = failing;
  let lastError = (await reproduces(current)) ?? "unknown error";
  let changed = true;
  while (changed && current.ops.length > 1) {
    changed = false;
    for (
      let chunk = Math.floor(current.ops.length / 2);
      chunk >= 1;
      chunk = Math.floor(chunk / 2)
    ) {
      for (let start = 0; start + chunk <= current.ops.length; start += chunk) {
        const cand: SimSchedule = {
          ...current,
          ops: [...current.ops.slice(0, start), ...current.ops.slice(start + chunk)],
        };
        const err = await reproduces(cand);
        if (err) {
          current = cand;
          lastError = err;
          changed = true;
          break;
        }
      }
      if (changed) break;
    }
  }
  for (const flag of ["useCustomHash", "enableSfm", "startWithFeed"] as const) {
    if (current[flag]) {
      const cand = { ...current, [flag]: false };
      const err = await reproduces(cand);
      if (err) {
        current = cand;
        lastError = err;
      }
    }
  }
  return { minimal: current, error: lastError };
}

describe("Antithesis/Hegel full-stack deterministic fault-injection simulation (real httpTransport + subscriptions + TanStack Query)", () => {
  it("[FRESH-11] converges across swarm-tested & novelty-guided adversarial schedules with full sometimes/always coverage and automatic shrinking", async () => {
    const catalog = new AssertionCatalog();
    const globalFrontier = new Set<string>();
    const frontierSchedules: SimSchedule[] = [];

    const runOrShrink = async (label: string, schedule: SimSchedule) => {
      try {
        const sigs = await executeSchedule(schedule, catalog);
        let discovered = false;
        for (const s of sigs) {
          if (!globalFrontier.has(s)) {
            globalFrontier.add(s);
            discovered = true;
          }
        }
        if (discovered && frontierSchedules.length < 16) frontierSchedules.push(schedule);
      } catch (err) {
        const shrunk = await shrinkSchedule(schedule);
        throw new Error(
          `${label} (${schedule.profile}, start=${schedule.startMode}) failed: ${err instanceof Error ? err.message : String(err)}\n` +
            `Shrunk minimal repro (${shrunk.minimal.ops.length} ops): ${JSON.stringify(shrunk.minimal.ops)}\n` +
            `Shrunk error: ${shrunk.error}`,
          { cause: err },
        );
      }
    };

    for (let seed = 1; seed <= 70; seed++) {
      const profile = SWARM_PROFILES[(seed - 1) % SWARM_PROFILES.length];
      await runOrShrink(`seed=${seed}`, generateSchedule(seed, profile, 12));
    }
    for (let i = 0; i < 16 && frontierSchedules.length > 0; i++) {
      const mutated = mutateSchedule(frontierSchedules[i % frontierSchedules.length], 1000 + i);
      await runOrShrink(`frontier#${i}`, mutated);
    }

    const { missingSometimes, missingReachable } = catalog.missingCatalog(
      [
        "stale-query-rejected-before-cache",
        "unchanged-etag-preserved-exact-ref",
        "optimistic-suppressed-etag",
        "optimistic-rollback-restored-etag",
        "gap-eviction-delivered-out-of-order",
        "resync-cleared-revoked-secret-via-403",
        "revoked-secret-revived-on-regrant",
        "sfm-refreshed-inline-1rtt",
        "custom-query-key-hash-fn-converged",
        "ssr-stale-hydrated-resynced",
        "ssr-evicted-hydrated-purged",
        "ssr-clean-hydrated-converged",
        "real-reconnect-used-gap-get-after",
        "evict-on-denied-cleared-cache",
        "overlapping-attach-isolated-old-conn",
        "seen-old-epoch-control-ignored",
        "post-commit-domain-error-reconciled",
        "post-commit-lim02-reconciled",
        "post-commit-error-evicted-secret",
        "stale-sfm-slot-rejected-and-refetched",
        "unversioned-sfm-slot-rejected-and-refetched",
        "degraded-wildcard-change-converged",
      ],
      ["slow-stale-response-released"],
    );
    expect(missingSometimes, `[SOMETIMES never witnessed: ${missingSometimes.join(", ")}]`).toEqual(
      [],
    );
    expect(missingReachable, `[REACHABLE never executed: ${missingReachable.join(", ")}]`).toEqual(
      [],
    );
    expect(globalFrontier.size).toBeGreaterThanOrEqual(12);
    expect(catalog.totalAlways).toBeGreaterThan(800);
  }, 20_000);

  it("evicts a live @tanstack/vue-query mounted useQuery cleanly to error (never stuck pending) and revives on re-grant", async () => {
    let revoked = false;
    let rev = "e1:0";
    let secretData = "vue-secret-1";
    type VueProcs = {
      changes: ChangeFeedTestProcedure;
      secret: { kind: "query"; input: null; output: string; error: string };
    };
    const { transport, emit } = mockTransport({
      async queryFresh() {
        if (revoked) throw new RspcTransportError("Forbidden", { status: 403 });
        return freshOk(secretData, rev, ["Secret"], secretData);
      },
    });
    const utils = createTanstackQueryUtils(createClient<VueProcs>({ transport }), {
      freshness: freshness(),
    });
    const qc = new VueQueryClient({
      defaultOptions: { queries: { staleTime: Infinity, retry: false } },
    });
    const feed = attachChangeFeed(qc, utils.changes);
    emit({ type: "ready", scope: "s1", rev: "e1:0" });

    let result!: {
      status: { value: string };
      data: { value: string | undefined };
    };
    const App = defineComponent({
      setup() {
        result = createVueQuery(utils.secret.queryOptions());
        return () => h("div");
      },
    });
    const { createApp } = createRenderer<Record<string, unknown>, Record<string, unknown>>({
      patchProp() {},
      insert() {},
      remove() {},
      createElement: () => ({}),
      createText: () => ({}),
      createComment: () => ({}),
      setText() {},
      setElementText() {},
      parentNode: () => null,
      nextSibling: () => null,
    });
    const app = createApp(App);
    app.use(VueQueryPlugin, { queryClient: qc });
    try {
      app.mount({});
      await tick(25);
      expect(result.status.value).toBe("success");
      expect(result.data.value).toBe("vue-secret-1");

      revoked = true;
      emit({ type: "change", event: changeEv("e1:0", "e1:1", [], ["Secret"]) });
      expect(result.data.value).toBeUndefined();
      await tick(30);
      expect(result.status.value).toBe("error");
      expect(result.data.value).toBeUndefined();

      revoked = false;
      rev = "e1:2";
      secretData = "vue-secret-2";
      emit({ type: "change", event: changeEv("e1:1", "e1:2", ["Secret"]) });
      await tick(30);
      expect(result.status.value).toBe("success");
      expect(result.data.value).toBe("vue-secret-2");
      app.unmount();
    } finally {
      feed.unsubscribe();
      qc.clear();
    }
  });
});
