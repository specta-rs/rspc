import {
  type CallOptions,
  type ChangeEvent,
  type ChangeFeedEvent,
  type ClientRuntime,
  extractContextIds,
  type FeedTransportState,
  isRspcError,
  parseRevision,
  type QueryFreshness,
  type RefreshedEntry,
  type RefreshRequest,
  type RspcError,
  RspcTransportError,
  type SingleFlightOptions,
  type Unsubscribable,
} from "@rspc/client";
import { hashKey, type InfiniteData, type Query, QueryClient } from "@tanstack/query-core";

import {
  type AttachChangeFeedOptions,
  type ChangeFeedHandle,
  type ChangeFeedSnapshot,
  hintPredicate,
  invalidateMatchedQueries,
  namespaceQueryPredicate,
  type QueryOwner,
  report,
} from "./engine";
import {
  assertNever,
  baseFresh,
  type ChangeOrigin,
  type CommittedMeta,
  clampSafeTimeoutMs,
  classifyQueryEffects,
  committedRev,
  committedScope,
  committedTags,
  computeReconnectAfter,
  conditionalEtagFor,
  EMPTY_SCOPE_MACHINE,
  type FreshCommitted,
  type Ids,
  isQueryRevStale,
  isSameCacheValue,
  type QueryEntry,
  type QueryEvalDecision,
  type ResolvedQueryDeps,
  reduceScope,
  type ScopeEffect,
  type ScopeEvent,
  type ScopeMachineState,
  type ScopePhase,
  type StagedFetch,
  transitionEvictCommitted,
  transitionManualWrite,
} from "./freshness-machine";
import { buildQueryKey } from "./keys";

export { isSameCacheValue };

type Providers = CallOptions["context"];

const DEFAULT_MAX_INFINITE_SFM_PAGES = 5;
const REMOTE: ChangeOrigin = { kind: "remote" };
const MAX_DEFERRED_EVENTS_PER_SCOPE = 128;

interface DeferredFeedItem {
  runtime: ClientRuntime;
  baseKey: readonly unknown[];
  event: ChangeFeedEvent;
}

export type Owner = QueryOwner;

const owners = new WeakMap<object, Owner>();
export function markQuery(fn: object, owner: Owner) {
  owners.set(fn, owner);
}
const ownerOf = (fn: unknown) => (typeof fn === "function" ? owners.get(fn) : undefined);

// Identify the cached query executing `queryKey`. A custom `queryKeyHashFn` can cache
// siblings under the same key object; if multiple siblings fetch concurrently, treat both
// as uncertified (no ETag, wildcard tags) rather than cross-contaminating validators.
function resolveExecutingQuery(
  client: QueryClient,
  store: FreshnessStore,
  queryKey: readonly unknown[],
): Query | undefined {
  let match: Query | undefined;
  let ambiguous: Query[] | undefined;
  for (const q of client.getQueryCache().getAll()) {
    if (q.queryKey !== queryKey || q.state.fetchStatus !== "fetching") continue;
    if (!match) {
      match = q;
    } else {
      ambiguous ??= [match];
      ambiguous.push(q);
    }
  }
  if (ambiguous) {
    for (const q of ambiguous) store.markUncertified(q);
    return undefined;
  }
  return match;
}

class FreshnessStore {
  readonly machines = new Map<string, ScopeMachineState>();
  /** Maps feed identity key (`[baseKey, boundContextIds]`) to its observed server scope. */
  readonly scopeByIdentity = new Map<string, string>();
  /** Unified per-Query WeakMap (committed + staged) — zero string-hash drift or leaks. */
  readonly entries = new WeakMap<Query, QueryEntry>();
  readonly ambiguous = new WeakSet<Query>();
  readonly fetched = new WeakSet<Query>();
  readonly rspcManualWrites = new WeakSet<Query>();
  readonly maxAgeTimers = new WeakMap<Query, ReturnType<typeof setTimeout>>();
  epochGeneration = 0;
  feedGeneration = 0;
  inFlightLocalWrites = 0;
  readonly deferred = new Map<
    string,
    DeferredFeedItem[] | { overflow: true; runtime: ClientRuntime; baseKey: readonly unknown[] }
  >();

  /** Resolve a safe tentative scope for a connecting feed identity without hijacking another identity's scope. */
  tentativeScopeFor(identityKey: string): string | undefined {
    const known = this.scopeByIdentity.get(identityKey);
    if (known) return known;
    if (this.machines.size !== 1) return undefined;
    const onlyScope = this.machines.keys().next().value;
    if (!onlyScope) return undefined;
    for (const [ownerKey, claimedScope] of this.scopeByIdentity) {
      if (claimedScope === onlyScope && ownerKey !== identityKey) {
        return undefined;
      }
    }
    return onlyScope;
  }

  /** Read-only view of scope phase (retained for diagnostics/test invariant checks). */
  getScopePhase(scope: string): ScopePhase | undefined {
    return this.machines.get(scope)?.phase;
  }

  getScopeMachine(scope: string): ScopeMachineState | undefined {
    return this.machines.get(scope);
  }

  constructor(private readonly client: QueryClient) {
    client.getQueryCache().subscribe((event) => {
      const query = event.query;
      if (event.type === "removed") {
        this.clearMaxAgeTimer(query);
        this.entries.delete(query);
        this.ambiguous.delete(query);
        this.fetched.delete(query);
        return;
      }
      if (event.type !== "updated") return;

      switch (event.action.type) {
        case "error": {
          const entry = this.entries.get(query);
          if (entry) entry.staged = undefined;
          return;
        }
        case "setState": {
          if (!this.rspcManualWrites.has(query)) {
            const entry = this.entries.get(query);
            if (entry) entry.staged = undefined;
          }
          return;
        }
        case "failed":
          // Preserve staged pages across TanStack's retryable `failed` action.
          return;
        case "fetch": {
          // TanStack only dispatches `"fetch"` on a new fetch attempt (never on retries).
          this.fetched.delete(query);
          const entry = this.entries.get(query);
          if (entry) entry.staged = undefined;
          return;
        }
        case "success": {
          const ranQueryFn = this.fetched.has(query);
          this.fetched.delete(query);
          const entry = this.entries.get(query);
          if (!event.action.manual) {
            if (entry?.staged) {
              const staged = entry.staged;
              entry.staged = undefined;
              const committed = this.commitStagedMeta(query, entry.committed, staged);
              if (committed) {
                const fullReplace =
                  !staged.infinite ||
                  (staged.pages?.length ?? 0) >=
                    ((query.state.data as InfiniteData<unknown> | undefined)?.pages?.length ?? 0);
                if (fullReplace) this.ambiguous.delete(query);
                entry.committed = committed;
                this.scheduleMaxAge(query, committed.maxAgeMs);
                return;
              }
            }
            if (entry) {
              if (
                entry.committed.kind === "fresh" &&
                !ranQueryFn &&
                (query.state.fetchMeta as { fetchMore?: unknown } | null)?.fetchMore &&
                (query.state.data as InfiniteData<unknown> | undefined)?.pages ===
                  (entry.committed.lastKnownData as InfiniteData<unknown> | undefined)?.pages
              ) {
                entry.committed = { ...entry.committed, lastKnownData: query.state.data };
                return;
              }
              this.clearMaxAgeTimer(query);
              entry.committed = { kind: "hydrated" };
            }
            return;
          }
          if (!this.rspcManualWrites.has(query) && entry) {
            entry.committed = transitionManualWrite(entry.committed, event.action.data);
          }
          return;
        }
        case "invalidate":
        case "pause":
        case "continue":
          return;
        default:
          return assertNever(event.action);
      }
    });
  }

  withManualWrite<T>(query: Query, fn: () => T): T {
    this.rspcManualWrites.add(query);
    try {
      return fn();
    } finally {
      this.rspcManualWrites.delete(query);
    }
  }

  private commitStagedMeta(
    query: Query,
    prev: CommittedMeta,
    staged: StagedFetch,
  ): FreshCommitted | undefined {
    if (staged.signal?.aborted) return undefined;
    if (!staged.infinite) {
      if (!staged.single) return undefined;
      const { fresh, effectiveTags } = staged.single;
      return {
        kind: "fresh",
        scope: fresh.scope,
        rev: fresh.rev,
        tags: effectiveTags,
        etag: fresh.etag,
        maxAgeMs: fresh.maxAgeMs,
        lastKnownData: query.state.data,
      };
    }
    const pages = staged.pages;
    if (!pages?.length) return undefined;
    const infData = query.state.data as InfiniteData<unknown> | undefined;
    const prevFresh = baseFresh(prev);
    const fullReplace = pages.length >= (infData?.pages?.length ?? pages.length);
    const pageEtagsByParam =
      !fullReplace && prevFresh?.pageEtagsByParam
        ? new Map(prevFresh.pageEtagsByParam)
        : new Map<string, string>();
    let tags: readonly string[] = !fullReplace ? (prevFresh?.tags ?? []) : [];
    let scope = fullReplace ? undefined : prevFresh?.scope;
    let rev = fullReplace ? undefined : prevFresh?.rev;
    let maxAgeMs = fullReplace ? undefined : prevFresh?.maxAgeMs;
    let etag = prevFresh?.etag;

    for (const item of pages) {
      pageEtagsByParam.set(item.paramHash, item.fresh.etag);
      tags = mergeTags(tags, item.effectiveTags);
      if (item.fresh.scope !== undefined) scope = item.fresh.scope;
      if (rev === undefined && item.fresh.rev !== undefined) rev = item.fresh.rev;
      if (item.fresh.maxAgeMs !== undefined) {
        maxAgeMs =
          maxAgeMs !== undefined ? Math.min(maxAgeMs, item.fresh.maxAgeMs) : item.fresh.maxAgeMs;
      }
      etag = item.fresh.etag;
    }
    // Exact bijection: retain ETags only for `pageParams` present in the loaded window.
    if (infData?.pageParams) {
      const live = new Set(infData.pageParams.map((p) => hashKey([p])));
      for (const k of pageEtagsByParam.keys()) {
        if (!live.has(k)) pageEtagsByParam.delete(k);
      }
    }
    return {
      kind: "fresh",
      scope,
      rev,
      tags,
      etag,
      pageEtagsByParam,
      maxAgeMs,
      lastKnownData: query.state.data,
    };
  }

  getCommitted = (query: Query): CommittedMeta =>
    this.entries.get(query)?.committed ?? { kind: "hydrated" };

  getStaged = (query: Query): StagedFetch | undefined => this.entries.get(query)?.staged;

  stageFetchResult(
    query: Query | undefined,
    item: {
      signal: AbortSignal | undefined;
      infinite: boolean;
      paramHash: string;
      fresh: QueryFreshness;
      effectiveTags: readonly string[];
    },
  ) {
    if (!query || item.signal?.aborted) return;
    let entry = this.entries.get(query);
    if (!entry) {
      entry = { committed: { kind: "hydrated" } };
      this.entries.set(query, entry);
    }
    const promise = query.promise;
    if (!item.infinite) {
      entry.staged = {
        signal: item.signal,
        promise,
        infinite: false,
        single: { fresh: item.fresh, effectiveTags: item.effectiveTags },
      };
      return;
    }
    const page = {
      paramHash: item.paramHash,
      fresh: item.fresh,
      effectiveTags: item.effectiveTags,
    };
    const prev = entry.staged;
    if (prev?.infinite && prev.signal === item.signal && prev.promise === promise && prev.pages) {
      const idx = prev.pages.findIndex((p) => p.paramHash === item.paramHash);
      if (idx !== -1) prev.pages[idx] = page;
      else prev.pages.push(page);
    } else {
      entry.staged = {
        signal: item.signal,
        promise,
        infinite: true,
        pages: [page],
      };
    }
  }

  setFreshCommitted(query: Query, committed: FreshCommitted) {
    this.ambiguous.delete(query);
    this.entries.set(query, { committed, staged: undefined });
    this.scheduleMaxAge(query, committed.maxAgeMs);
  }

  markUncertified(query: Query) {
    this.ambiguous.add(query);
    this.clearMaxAgeTimer(query);
    this.entries.set(query, { committed: { kind: "hydrated" } });
  }

  markEvicted(query: Query, keepObserved: boolean) {
    this.clearMaxAgeTimer(query);
    this.ambiguous.delete(query);
    const prev = this.entries.get(query);
    if (!keepObserved) {
      this.entries.delete(query);
    } else {
      this.entries.set(query, {
        committed: transitionEvictCommitted(prev),
        staged: undefined,
      });
    }
  }

  clearStaged(query: Query) {
    const entry = this.entries.get(query);
    if (entry) entry.staged = undefined;
  }

  private clearMaxAgeTimer(query: Query) {
    const prev = this.maxAgeTimers.get(query);
    if (prev !== undefined) {
      clearTimeout(prev);
      this.maxAgeTimers.delete(query);
    }
  }

  private scheduleMaxAge(query: Query, maxAgeMs: number | undefined) {
    this.clearMaxAgeTimer(query);
    const safeDelay = clampSafeTimeoutMs(maxAgeMs);
    if (safeDelay === undefined) return;
    const cache = this.client.getQueryCache();
    const timer = setTimeout(() => {
      this.maxAgeTimers.delete(query);
      if (cache.get(query.queryHash) !== query) return;
      query.invalidate();
      if (query.isActive() && !query.isStatic() && query.state.fetchStatus === "idle") {
        void query.fetch().catch(() => undefined);
      }
    }, safeDelay);
    if (typeof timer === "object" && timer !== null && "unref" in timer) {
      (timer as { unref?: () => void }).unref?.();
    }
    this.maxAgeTimers.set(query, timer);
  }

  deferFeedEvent(scope: string | undefined, item: DeferredFeedItem) {
    const key = scope ?? "";
    const cur = this.deferred.get(key);
    if (cur && !Array.isArray(cur)) return;
    const queue = cur ?? [];
    if (queue.length >= MAX_DEFERRED_EVENTS_PER_SCOPE) {
      this.deferred.set(key, {
        overflow: true,
        runtime: item.runtime,
        baseKey: item.baseKey,
      });
      return;
    }
    queue.push(item);
    this.deferred.set(key, queue);
  }

  takeDeferredBefore(
    scope: string,
    localRevStr: string | undefined,
  ): { earlier: ChangeEvent[]; overflowed: boolean } {
    const cur = this.deferred.get(scope);
    if (!cur) return { earlier: [], overflowed: false };
    if (!Array.isArray(cur)) {
      this.deferred.delete(scope);
      return { earlier: [], overflowed: true };
    }
    const localRev = parseRevision(localRevStr);
    if (!localRev) return { earlier: [], overflowed: false };
    const earlier: { seq: number; event: ChangeEvent }[] = [];
    const remaining: DeferredFeedItem[] = [];
    for (const item of cur) {
      const evRev = item.event.type === "change" ? parseRevision(item.event.event.rev) : undefined;
      if (evRev && evRev.epoch === localRev.epoch && evRev.seq < localRev.seq) {
        earlier.push({
          seq: evRev.seq,
          event: (item.event as Extract<ChangeFeedEvent, { type: "change" }>).event,
        });
      } else {
        remaining.push(item);
      }
    }
    if (remaining.length) this.deferred.set(scope, remaining);
    else this.deferred.delete(scope);
    earlier.sort((a, b) => a.seq - b.seq);
    return { earlier: earlier.map((e) => e.event), overflowed: false };
  }

  private minCachedSeqInScope(scope: string, epoch: string): number | undefined {
    let minSeq: number | undefined;
    for (const query of this.client.getQueryCache().getAll()) {
      const committed = this.getCommitted(query);
      if (committedScope(committed) !== scope) continue;
      const parsed = parseRevision(committedRev(committed));
      if (parsed?.epoch === epoch && (minSeq === undefined || parsed.seq < minSeq)) {
        minSeq = parsed.seq;
      }
    }
    return minSeq;
  }

  private dispatchScope(
    scope: string | undefined,
    event: ScopeEvent,
  ): {
    readonly effects: readonly ScopeEffect[];
    readonly decision: QueryEvalDecision | undefined;
  } {
    const prev =
      scope !== undefined ? (this.machines.get(scope) ?? EMPTY_SCOPE_MACHINE) : EMPTY_SCOPE_MACHINE;
    const res = reduceScope(prev, this.epochGeneration, event);
    this.epochGeneration = res.nextEpochGen;
    if (scope !== undefined) {
      if (res.nextMachine.phase || res.nextMachine.conn) {
        this.machines.set(scope, res.nextMachine);
      } else {
        this.machines.delete(scope);
      }
    }
    return { effects: res.effects, decision: res.decision };
  }

  evaluateQuery(
    scope: string,
    rev: string,
    tags: readonly string[],
    fetchStartEpochGen: number,
  ): QueryEvalDecision {
    return (
      this.dispatchScope(scope, {
        kind: "query-response",
        scope,
        rev,
        tags,
        fetchStartEpochGen,
      }).decision ?? { kind: "accept" }
    );
  }

  isResponseStale(
    scope: string,
    rev: string,
    tags: readonly string[],
    fetchStartEpochGen = Number.MAX_SAFE_INTEGER,
  ): boolean {
    return isQueryRevStale(this.machines.get(scope)?.phase, rev, tags, fetchStartEpochGen);
  }

  applyReady(
    scope: string,
    rev: string,
    opts: {
      connId: number | undefined;
      hasHydratedQueries: boolean;
    },
  ): readonly ScopeEffect[] {
    const parsed = parseRevision(rev);
    const cachedMinSeq = parsed ? this.minCachedSeqInScope(scope, parsed.epoch) : undefined;
    return this.dispatchScope(scope, {
      kind: "ready",
      connId: opts.connId,
      scope,
      rev,
      cachedMinSeq,
      hasHydratedQueries: opts.hasHydratedQueries,
    }).effects;
  }

  applyResync(scope: string, rev: string, connId: number | undefined): readonly ScopeEffect[] {
    return this.dispatchScope(scope, {
      kind: "resync",
      connId,
      scope,
      rev,
    }).effects;
  }

  markFeedConnect(
    scope: string,
    connId: number,
    attempt: number,
    after: string | undefined,
    handshakeStartEpochGen = this.epochGeneration,
  ): void {
    this.dispatchScope(scope, {
      kind: "feed-connect",
      connId,
      attempt,
      after,
      handshakeStartEpochGen,
    });
  }

  markFeedDisconnect(scope: string, connId: number): void {
    this.dispatchScope(scope, {
      kind: "feed-disconnect",
      connId,
    });
  }

  hasHydratedQueries(runtime: ClientRuntime, baseKey: readonly unknown[]): boolean {
    for (const query of this.client.getQueryCache().getAll()) {
      if (query.state.status !== "success") continue;
      const deps = resolveQueryDeps(this, runtime, baseKey, query);
      if (deps?.committed.kind === "hydrated") return true;
    }
    return false;
  }

  applyChange(
    scope: string | undefined,
    change: ChangeEvent,
    origin: ChangeOrigin,
    opts: {
      connId: number | undefined;
      hasHydratedQueries: boolean;
    },
  ): readonly ScopeEffect[] {
    const parsed = scope !== undefined ? parseRevision(change.rev) : undefined;
    const cachedMinSeq =
      scope !== undefined && parsed ? this.minCachedSeqInScope(scope, parsed.epoch) : undefined;
    return this.dispatchScope(scope, {
      kind: "change",
      connId: opts.connId,
      scope,
      change,
      origin,
      cachedMinSeq,
      hasHydratedQueries: opts.hasHydratedQueries,
    }).effects;
  }

  reconnectAfterRev(scope: string): string | undefined {
    const phase = this.machines.get(scope)?.phase;
    if (!phase) return undefined;
    const cachedMinSeq =
      phase.kind === "unattached" ? this.minCachedSeqInScope(scope, phase.epoch) : undefined;
    return computeReconnectAfter(phase, cachedMinSeq);
  }
}

const stores = new WeakMap<QueryClient, WeakMap<object, FreshnessStore>>();

export function getFreshnessStore(client: QueryClient, runtime: ClientRuntime): FreshnessStore {
  let byRuntime = stores.get(client);
  if (!byRuntime) {
    byRuntime = new WeakMap();
    stores.set(client, byRuntime);
  }
  let store = byRuntime.get(runtime.root);
  if (!store) {
    store = new FreshnessStore(client);
    byRuntime.set(runtime.root, store);
  }
  return store;
}

const samePath = (a: readonly string[], b: readonly string[]) =>
  a.length === b.length && a.every((seg, i) => seg === b[i]);

const queryStaticReads = (runtime: ClientRuntime, path: readonly string[]) =>
  runtime.freshness?.queries.find((q) => samePath(q.path, path))?.reads ?? [];

function extractQueryPath(
  queryKey: readonly unknown[],
  baseKey: readonly unknown[],
): readonly string[] | undefined {
  if (
    queryKey.length <= baseKey.length + 1 ||
    hashKey(queryKey.slice(0, baseKey.length)) !== hashKey(baseKey)
  ) {
    return undefined;
  }
  const segments = queryKey.slice(baseKey.length, -1);
  return segments.every((s): s is string => typeof s === "string") ? segments : undefined;
}

function mergeTags(
  runtimeTags: readonly string[] | undefined,
  staticTags: readonly string[],
): readonly string[] {
  if (!runtimeTags?.length) return staticTags;
  if (!staticTags.length) return runtimeTags;
  return [...new Set([...runtimeTags, ...staticTags])];
}

function findExistingInfinitePageValue(
  prevInf: InfiniteData<unknown> | undefined,
  pageParamHash: string,
  pageParam: unknown,
): unknown {
  if (!prevInf?.pages?.length || !prevInf.pageParams?.length) return undefined;
  const exact = prevInf.pageParams.indexOf(pageParam);
  if (exact !== -1) return prevInf.pages[exact];
  const idx = prevInf.pageParams.findIndex((p) => hashKey([p]) === pageParamHash);
  return idx !== -1 ? prevInf.pages[idx] : undefined;
}

export interface ExecuteFreshQueryParams {
  client: QueryClient;
  runtime: ClientRuntime;
  baseKey: readonly unknown[];
  path: readonly string[];
  queryKey: readonly unknown[];
  input: unknown;
  call: CallOptions;
  signal?: AbortSignal | undefined;
  infinite: boolean;
  pageParam?: unknown;
  initialPageParam?: unknown;
  inputFor?: ((param: unknown) => unknown) | undefined;
}

export async function executeFreshQuery(params: ExecuteFreshQueryParams): Promise<unknown> {
  const { client, runtime, baseKey, path, queryKey, input, call, signal, infinite, pageParam } =
    params;
  const store = getFreshnessStore(client, runtime);
  const staticReads = queryStaticReads(runtime, path);
  const pageParamHash = infinite ? hashKey([pageParam]) : "";

  for (let attempt = 0; attempt < 3; attempt++) {
    const query = resolveExecutingQuery(client, store, queryKey);
    const committed = query ? store.getCommitted(query) : ({ kind: "hydrated" } as const);
    const existingValue = infinite
      ? findExistingInfinitePageValue(
          query?.state.data as InfiniteData<unknown> | undefined,
          pageParamHash,
          pageParam,
        )
      : query?.state.data;
    const expectedEtag =
      attempt === 0 && existingValue !== undefined
        ? conditionalEtagFor(committed, infinite ? pageParamHash : undefined)
        : undefined;

    const epochGenBefore = store.epochGeneration;
    const res = await runtime.queryFresh(path, input, {
      ...call,
      signal,
      ...(expectedEtag ? { etag: expectedEtag } : {}),
    });

    // Never evaluate or stage a cancelled/superseded fetch (prevents ETag poisoning).
    if (signal?.aborted) {
      throw signal.reason ?? new DOMException("The operation was aborted.", "AbortError");
    }

    const fresh = res.fresh;
    const effectiveTags = mergeTags(fresh?.tags, staticReads);

    if (fresh?.scope && fresh.rev) {
      const decision = store.evaluateQuery(fresh.scope, fresh.rev, effectiveTags, epochGenBefore);
      switch (decision.kind) {
        case "reject-stale":
          if (attempt < 2) continue;
          throw new RspcTransportError("rspc query returned causally stale data after retries");
        case "accept-new-epoch": {
          const cur = resolveExecutingQuery(client, store, queryKey);
          void runScopeEffects(
            client,
            store,
            runtime,
            baseKey,
            [{ kind: "resync-all", scope: decision.scope }],
            { exclude: cur },
          ).catch(report);
          break;
        }
        case "accept":
          break;
        default:
          return assertNever(decision);
      }
    }

    const activeQuery = resolveExecutingQuery(client, store, queryKey);
    if (activeQuery) store.fetched.add(activeQuery);
    if (infinite && activeQuery) {
      const staged = store.getStaged(activeQuery);
      if (
        staged?.infinite &&
        staged.signal === signal &&
        staged.promise === activeQuery.promise &&
        staged.pages?.some(
          (p) =>
            p.fresh.scope !== undefined &&
            p.fresh.rev !== undefined &&
            store.isResponseStale(p.fresh.scope, p.fresh.rev, p.effectiveTags),
        )
      ) {
        store.clearStaged(activeQuery);
        throw new RspcTransportError(
          "rspc infinite query became causally stale while fetching pages",
        );
      }
    }

    if (res.unchanged && existingValue === undefined) {
      if (attempt < 2) continue;
      throw new RspcTransportError("rspc conditional query returned unchanged without cached data");
    }
    if (fresh) {
      store.stageFetchResult(activeQuery, {
        signal,
        infinite,
        paramHash: pageParamHash,
        fresh,
        effectiveTags,
      });
    }
    return res.unchanged ? existingValue : res.data;
  }
  throw new RspcTransportError("rspc query exhausted freshness retries");
}

function resolveQueryDeps(
  store: FreshnessStore,
  runtime: ClientRuntime,
  baseKey: readonly unknown[],
  query: Query,
): ResolvedQueryDeps | undefined {
  const keyMeta = query.queryKey.at(-1) as
    | { type?: string; skipped?: boolean; context?: Ids }
    | undefined;
  if (!keyMeta || keyMeta.skipped || (keyMeta.type !== "query" && keyMeta.type !== "infinite")) {
    return undefined;
  }
  const owner = ownerOf(query.options.queryFn);
  if (owner && owner.runtime.root !== runtime.root) return undefined;
  const path = owner?.request.path ?? extractQueryPath(query.queryKey, baseKey);
  if (!path) return undefined;

  const committed = store.getCommitted(query);
  const staged = store.getStaged(query);
  const staticTags = queryStaticReads(runtime, path);
  let tags = store.ambiguous.has(query) ? ["*"] : mergeTags(committedTags(committed), staticTags);
  let stagedScope: string | undefined;
  let hasStaged = false;
  if (staged) {
    const items = !staged.infinite ? (staged.single ? [staged.single] : []) : (staged.pages ?? []);
    for (const item of items) {
      hasStaged = true;
      tags = mergeTags(tags, item.effectiveTags);
      stagedScope ??= item.fresh.scope;
    }
  }
  return {
    committed,
    stagedScope,
    tags,
    hasStaged,
    staticTagCount: staticTags.length,
    queryContext: keyMeta.context,
  };
}

function eligible(
  query: Query,
  runtime: ClientRuntime,
  baseKey: readonly unknown[],
  context: Providers,
): Owner | undefined {
  const current = ownerOf(query.options.queryFn);
  if (
    !current ||
    !query.isActive() ||
    query.isStatic() ||
    query.state.status !== "success" ||
    query.state.fetchStatus !== "idle" ||
    query.state.isInvalidated ||
    query.queryHash !== hashKey(query.queryKey)
  )
    return undefined;
  const belongs = (owner: Owner | undefined) =>
    owner?.runtime.root === runtime.root &&
    owner.queryHash === query.queryHash &&
    hashKey([...baseKey, ...owner.request.path]) === hashKey(query.queryKey.slice(0, -1)) &&
    Object.entries(owner.context ?? {}).every(
      ([k, p]) => p !== undefined && context && Object.hasOwn(context, k) && context[k] === p,
    );
  return belongs(current) && query.observers.every((o) => belongs(ownerOf(o.options.queryFn)))
    ? current
    : undefined;
}

interface SnapshotEntry {
  query: Query;
  state: Query["state"];
  owner: Owner;
  request: RefreshRequest;
}

function snapshot(
  client: QueryClient,
  store: FreshnessStore,
  runtime: ClientRuntime,
  baseKey: readonly unknown[],
  context: Providers,
  maxCandidates?: number,
  maxInfinitePages = DEFAULT_MAX_INFINITE_SFM_PAGES,
): SnapshotEntry[] {
  try {
    return client
      .getQueryCache()
      .getAll()
      .flatMap((query): SnapshotEntry[] => {
        const owner = eligible(query, runtime, baseKey, context);
        if (!owner) return [];
        const committed = store.getCommitted(query);
        const dynTags = committedTags(committed);
        const tags = dynTags.length ? dynTags : undefined;

        if (owner.infinite) {
          if (maxInfinitePages <= 0 || !owner.inputFor || !owner.getNextPageParam) return [];
          const data = query.state.data as InfiniteData<unknown> | undefined;
          const pageCount = data?.pages?.length ?? 0;
          if (
            pageCount < 1 ||
            pageCount > maxInfinitePages ||
            !Array.isArray(data?.pageParams) ||
            data.pageParams.length !== pageCount
          )
            return [];
          const firstParam = data.pageParams[0];
          const startInput =
            firstParam === owner.initialPageParam ||
            hashKey([firstParam]) === hashKey([owner.initialPageParam])
              ? owner.request.input
              : owner.inputFor(firstParam);
          const mapped =
            committed.kind === "fresh" && committed.pageEtagsByParam?.size
              ? data.pageParams.map((p) => conditionalEtagFor(committed, hashKey([p])) ?? null)
              : undefined;
          const etags = mapped?.some((e) => e !== null) ? mapped : undefined;
          return [
            {
              query,
              state: query.state,
              owner,
              request: {
                ...owner.request,
                input: startInput,
                pages: pageCount,
                ...(etags ? { etags } : {}),
                ...(tags ? { tags } : {}),
              },
            },
          ];
        }
        const etag = conditionalEtagFor(committed);
        return [
          {
            query,
            state: query.state,
            owner,
            request: {
              ...owner.request,
              ...(etag ? { etag } : {}),
              ...(tags ? { tags } : {}),
            },
          },
        ];
      })
      .toSorted(
        (a, b) =>
          b.state.dataUpdatedAt - a.state.dataUpdatedAt ||
          (a.query.queryHash < b.query.queryHash
            ? -1
            : a.query.queryHash > b.query.queryHash
              ? 1
              : 0),
      )
      .slice(0, maxCandidates);
  } catch (err) {
    report(err);
    return [];
  }
}

async function evictMatchedQueries(
  client: QueryClient,
  store: FreshnessStore,
  predicate: (query: Query) => boolean,
): Promise<Set<Query>> {
  const matched = client.getQueryCache().findAll({ predicate });
  const evicted = new Set<Query>(matched);
  if (!matched.length) return evicted;
  const toRemove: Query[] = [];
  for (const query of matched) {
    const observed = query.getObserversCount() > 0;
    void query.cancel({ silent: true });
    store.markEvicted(query, observed);
    query.setState({
      data: undefined,
      dataUpdatedAt: 0,
      status: "pending",
      fetchStatus: "idle",
      error: null,
      isInvalidated: true,
    });
    if (!observed) toRemove.push(query);
    else if (query.isActive() && !query.isStatic()) void query.fetch().catch(() => undefined);
  }
  if (toRemove.length) client.removeQueries({ predicate: (q) => toRemove.includes(q) });
  return evicted;
}

const MUTATION_ID_ERROR =
  "mutationOptions({ refresh }) requires @tanstack/query-core to expose `mutationId` on `MutationFunctionContext`. Apply the 1-line patch documented in @rspc/tanstack-query README or upgrade once https://github.com/TanStack/query/discussions/12870 lands (tracked in https://github.com/specta-rs/rspc/issues/411).";

let mutationIdSupported: boolean | undefined;

export function validateRefresh(
  runtime?: ClientRuntime,
  manifestQueries?: readonly (readonly string[])[],
  mode?: SingleFlightOptions | "invalidate" | "nonInvalidating",
  path?: readonly string[],
  asks?: readonly RefreshRequest[],
): void {
  if (!runtime || !path || !asks) throw new TypeError(MUTATION_ID_ERROR);
  if (
    typeof mode !== "object" ||
    !asks.every(
      (r) =>
        r.from &&
        runtime.owns(r) &&
        manifestQueries?.some(
          (parts) => parts.length === r.path.length && parts.every((part, i) => part === r.path[i]),
        ),
    )
  ) {
    throw new TypeError(
      `refresh at "${path.join(".")}" needs freshness({ singleFlight }), an effectful single-flight mutation without rspc overrides, and this client's single-flight .fromResult() offers`,
    );
  }
  if (mutationIdSupported === undefined) {
    let seen = false;
    const client = new QueryClient();
    void client
      .getMutationCache()
      .build(client, {
        gcTime: Infinity,
        networkMode: "always",
        onMutate: (_vars: void, ctx: unknown) => {
          seen = typeof (ctx as { mutationId?: unknown } | undefined)?.mutationId === "number";
        },
        mutationFn: () => Promise.resolve(),
      })
      .execute(undefined)
      .catch(() => undefined);
    client.clear();
    mutationIdSupported = seen;
  }
  if (!mutationIdSupported) throw new TypeError(MUTATION_ID_ERROR);
}

/** A versioned write accepts only an inline read at or past its own revision. */
function coversMutation(fresh: QueryFreshness | undefined, change: ChangeEvent | undefined) {
  const mutRev = change?.scope && change.rev ? parseRevision(change.rev) : undefined;
  if (!mutRev) return true;
  const rev = fresh?.scope === change?.scope ? parseRevision(fresh?.rev) : undefined;
  return !!rev && rev.epoch === mutRev.epoch && rev.seq >= mutRev.seq;
}

/** An inline read must be current against the scope as it stands, without moving its epoch. */
function admitInline(
  store: FreshnessStore,
  fresh: QueryFreshness | undefined,
  tags: readonly string[],
  dispatchEpochGen: number,
) {
  const rev = fresh?.scope ? parseRevision(fresh.rev) : undefined;
  if (!fresh?.scope || !fresh.rev || !rev) return true;
  const epoch = store.getScopeMachine(fresh.scope)?.phase?.epoch;
  return (
    (epoch === undefined || epoch === rev.epoch) &&
    !store.isResponseStale(fresh.scope, fresh.rev, tags, dispatchEpochGen)
  );
}

function commitFresh(
  store: FreshnessStore,
  query: Query,
  fresh: QueryFreshness | undefined,
  tags: readonly string[],
  data: unknown,
  dispatchEpochGen: number,
  prevScope?: string,
  pageEtagsByParam?: ReadonlyMap<string, string>,
) {
  if (!fresh) return;
  if (fresh.scope && fresh.rev) {
    store.evaluateQuery(fresh.scope, fresh.rev, tags, dispatchEpochGen);
  }
  store.setFreshCommitted(query, {
    kind: "fresh",
    scope: fresh.scope ?? prevScope,
    rev: fresh.rev,
    tags,
    etag: fresh.etag,
    ...(pageEtagsByParam ? { pageEtagsByParam } : {}),
    maxAgeMs: fresh.maxAgeMs,
    lastKnownData: data,
  });
}

/**
 * Publish a result-offer slot under its cache key while that key is absent. The query enters
 * the cache already successful, so its first event is `added` with data: no fetch state, no
 * synthetic success event, and nothing for a listener to race.
 */
function publishCold(
  client: QueryClient,
  store: FreshnessStore,
  queryKey: readonly unknown[],
  slot: RefreshedEntry,
  tags: readonly string[],
  dispatchEpochGen: number,
  alive: () => boolean,
) {
  const cache = client.getQueryCache();
  const options = client.defaultQueryOptions({ queryKey });
  if (options.initialData !== undefined || cache.get(options.queryHash)) return;
  const query = cache.build(client, options, {
    data: slot.data,
    dataUpdateCount: 1,
    dataUpdatedAt: Date.now(),
    error: null,
    errorUpdateCount: 0,
    errorUpdatedAt: 0,
    fetchFailureCount: 0,
    fetchFailureReason: null,
    fetchMeta: null,
    isInvalidated: false,
    status: "success",
    fetchStatus: "idle",
  });
  // `added` listeners ran synchronously. One that cleared the client takes the entry with it;
  // one that wrote, refetched or replaced it owns it now, and gets no validator from the slot.
  if (cache.get(options.queryHash) !== query) return;
  if (!alive()) {
    cache.remove(query);
    return;
  }
  const { state } = query;
  if (state.data === slot.data && state.dataUpdateCount === 1 && state.fetchStatus === "idle") {
    commitFresh(store, query, slot.fresh, tags, slot.data, dispatchEpochGen);
  }
}

function applyRefreshedSlot(
  client: QueryClient,
  store: FreshnessStore,
  runtime: ClientRuntime,
  entry: SnapshotEntry,
  slot: RefreshedEntry,
  baseKey: readonly unknown[],
  providers: Providers,
  matches: (query: Query) => boolean,
  mutationChange: ChangeEvent | undefined,
  dispatchEpochGen: number,
): boolean {
  const { query, state, owner } = entry;
  if (
    client.getQueryCache().get(query.queryHash) !== query ||
    query.state !== state ||
    !matches(query) ||
    !eligible(query, runtime, baseKey, providers)
  ) {
    return false;
  }
  if (!coversMutation(slot.fresh, mutationChange)) return false;
  const effectiveTags = mergeTags(slot.fresh?.tags, queryStaticReads(runtime, owner.request.path));
  if (!admitInline(store, slot.fresh, effectiveTags, dispatchEpochGen)) return false;

  const prevScope = committedScope(store.getCommitted(query));
  const commitSlot = (
    nextData: unknown,
    writeData: boolean,
    pageEtagsByParam?: ReadonlyMap<string, string>,
  ) => {
    if (writeData) {
      store.withManualWrite(query, () => query.setData(nextData, { manual: true }));
    }
    commitFresh(
      store,
      query,
      slot.fresh,
      effectiveTags,
      nextData,
      dispatchEpochGen,
      prevScope,
      pageEtagsByParam,
    );
    return true;
  };

  if (slot.pages) {
    const prevData = query.state.data as InfiniteData<unknown> | undefined;
    if (
      !prevData ||
      !Array.isArray(prevData.pages) ||
      !Array.isArray(prevData.pageParams) ||
      !prevData.pageParams.length ||
      !owner.inputFor ||
      !owner.getNextPageParam
    )
      return false;
    const pages: unknown[] = [];
    const pageParams: unknown[] = [];
    const pageEtags = new Map<string, string>();
    for (let i = 0; i < slot.pages.length; i++) {
      const pageSlot = slot.pages[i];
      if (!pageSlot) return false;
      const param =
        i === 0
          ? prevData.pageParams[0]
          : owner.getNextPageParam(pages[i - 1], pages, pageParams[i - 1], pageParams);
      if (i > 0 && (param === undefined || param === null)) return false;
      pageParams.push(param);
      if (pageSlot.unchanged) {
        if (
          i >= prevData.pages.length ||
          (i > 0 && hashKey([param]) !== hashKey([prevData.pageParams[i]]))
        ) {
          return false;
        }
        pages.push(prevData.pages[i]);
      } else {
        pages.push(pageSlot.data);
      }
      pageEtags.set(hashKey([param]), pageSlot.etag);
    }
    return commitSlot({ pages, pageParams }, true, pageEtags);
  }

  if (slot.unchanged) return commitSlot(query.state.data, false);
  if (slot.data === undefined) return false;
  return commitSlot(slot.data, true);
}

/** Single-pass unified effect executor shared by scoped & unscoped mutations and SSE events. */
async function runScopeEffects(
  client: QueryClient,
  store: FreshnessStore,
  runtime: ClientRuntime,
  baseKey: readonly unknown[],
  effects: readonly ScopeEffect[],
  opts?: {
    exclude?: Query | undefined;
    hintMatch?: ((q: Query) => boolean) | undefined;
    beforeInvalidate?: (matches: (q: Query) => boolean, applied: Set<Query>) => void;
  },
): Promise<void> {
  const applied = new Set<Query>(opts?.exclude ? [opts.exclude] : []);
  const toEvict: Query[] = [];
  const toDropInactive: Query[] = [];
  const toInvalidate = new Set<Query>();

  for (const query of client.getQueryCache().getAll()) {
    if (applied.has(query)) continue;
    const deps = effects.length ? resolveQueryDeps(store, runtime, baseKey, query) : undefined;
    const cls = deps ? classifyQueryEffects(deps, effects) : "none";
    if (cls === "evict") {
      toEvict.push(query);
    } else if (cls === "resync") {
      if (query.getObserversCount() === 0) toDropInactive.push(query);
      else toInvalidate.add(query);
    } else if (cls === "invalidate" || opts?.hintMatch?.(query)) {
      toInvalidate.add(query);
    }
  }

  if (toEvict.length) {
    const evictSet = new Set(toEvict);
    const evicted = await evictMatchedQueries(client, store, (q) => evictSet.has(q));
    for (const q of evicted) applied.add(q);
  }
  if (toDropInactive.length) {
    for (const q of toDropInactive) {
      store.markEvicted(q, false);
      applied.add(q);
    }
    client.removeQueries({ predicate: (q) => toDropInactive.includes(q) });
  }
  const matches = (q: Query) => toInvalidate.has(q);
  opts?.beforeInvalidate?.(matches, applied);
  if (toInvalidate.size) {
    await invalidateMatchedQueries(client, matches, applied);
  }
}

function collectMutationChangeEffects(
  store: FreshnessStore,
  runtime: ClientRuntime,
  baseKey: readonly unknown[],
  change: ChangeEvent,
  localOrigin: ChangeOrigin,
): ScopeEffect[] {
  const effects: ScopeEffect[] = [];
  if (change.scope) {
    const { earlier, overflowed } = store.takeDeferredBefore(change.scope, change.rev);
    if (overflowed) effects.push({ kind: "resync-all", scope: change.scope });
    for (const prevChange of earlier) {
      effects.push(
        ...store.applyChange(
          change.scope,
          prevChange,
          { kind: "remote" },
          {
            connId: undefined,
            hasHydratedQueries: store.hasHydratedQueries(runtime, baseKey),
          },
        ),
      );
    }
  }
  effects.push(
    ...store.applyChange(change.scope, change, localOrigin, {
      connId: undefined,
      hasHydratedQueries: store.hasHydratedQueries(runtime, baseKey),
    }),
  );
  return effects;
}

/** Only generated, explicitly non-invalidating mutations may skip overlap tracking. */
export async function executeMutation(
  runtime: ClientRuntime,
  client: QueryClient,
  baseKey: readonly unknown[],
  mode: SingleFlightOptions | "invalidate" | "nonInvalidating",
  path: readonly string[],
  input: unknown,
  call?: CallOptions,
  refresh: readonly RefreshRequest[] = [],
  overrides?: Providers,
  mutationId?: number,
) {
  if (refresh.length && typeof mutationId !== "number") {
    validateRefresh();
  }
  const alive = () =>
    typeof mutationId === "number" &&
    client
      .getMutationCache()
      .getAll()
      .some((m) => m.mutationId === mutationId);
  const providers = call?.context && { ...call.context };
  // The server runs each target with this request's headers, so a published key carries the
  // same providers, projected onto the target's declared context.
  const explicit = refresh.map((request) => ({
    request,
    key(wireInput: unknown) {
      const target = runtime.resolveContext(request.path, overrides);
      return Object.entries(target ?? {}).every(
        ([k, p]) => providers && Object.hasOwn(providers, k) && providers[k] === p,
      )
        ? buildQueryKey(
            baseKey,
            request.path,
            wireInput,
            false,
            extractContextIds(target && { ...target }),
          )
        : undefined;
    },
  }));
  const ids = extractContextIds(providers);
  const writes = runtime.writes.get(client) ?? { generation: 0, active: 0 };
  runtime.writes.set(client, writes);
  const store = getFreshnessStore(client, runtime);
  const dispatchEpochGen = store.epochGeneration;
  const localOrigin: ChangeOrigin = { kind: "local", ids, epochGen: dispatchEpochGen };
  const tracked = mode !== "nonInvalidating";
  const offer = typeof mode === "object" && writes.active === 0;
  if (tracked) {
    writes.active++;
    writes.generation++;
    store.inFlightLocalWrites++;
  }
  const generation = writes.generation;
  try {
    const entries = offer
      ? snapshot(
          client,
          store,
          runtime,
          baseKey,
          providers,
          mode.maxCandidates,
          mode.maxInfinitePages ?? DEFAULT_MAX_INFINITE_SFM_PAGES,
        )
      : [];
    // Result offers go first so the count and byte budgets favour them.
    const asks = offer && alive() ? explicit : [];
    const offers = [...asks, ...entries].map((e) => e.request);
    const opts = offer && offers.length ? { ...call, ...mode, refresh: offers } : call;
    const attempt = await runtime.tryMutation(path, input, opts);
    if (!attempt.ok) {
      const { error, change, unanswered } = attempt;
      try {
        if (change) {
          if (!tracked) writes.generation++;
          const effects = collectMutationChangeEffects(
            store,
            runtime,
            baseKey,
            change,
            localOrigin,
          );
          await runScopeEffects(client, store, runtime, baseKey, effects);
        } else if (tracked && unanswered) {
          await invalidateMatchedQueries(
            client,
            namespaceQueryPredicate(baseKey, ids),
            new Set(),
            true,
          );
        }
      } catch (reconcileErr) {
        report(reconcileErr);
      }
      throw error;
    }
    const { data, invalidations, refreshed, change } = attempt.value;
    // Result-offer slots. A key that is already cached is warm: its slot goes through the
    // warm path, so the server's read is never thrown away for a second request.
    const cold = (matches?: (q: Query) => boolean, applied?: Set<Query>) => {
      for (const slot of refreshed) {
        const ask = asks[slot.index];
        if (!ask || writes.generation !== generation || !alive()) continue;
        try {
          const queryKey = ask.key(slot.input);
          if (!queryKey) continue;
          const hash = client.defaultQueryOptions({ queryKey }).queryHash;
          const entry = entries.find((e) => e.query.queryHash === hash);
          if (entry) {
            if (
              matches &&
              applyRefreshedSlot(
                client,
                store,
                runtime,
                entry,
                slot,
                baseKey,
                providers,
                matches,
                change,
                dispatchEpochGen,
              )
            ) {
              applied?.add(entry.query);
            }
            continue;
          }
          const tags = mergeTags(slot.fresh?.tags, queryStaticReads(runtime, ask.request.path));
          if (
            coversMutation(slot.fresh, change) &&
            admitInline(store, slot.fresh, tags, dispatchEpochGen)
          ) {
            publishCold(client, store, queryKey, slot, tags, dispatchEpochGen, alive);
          }
        } catch (err) {
          report(err);
        }
      }
    };
    if (!invalidations.length && !change) {
      // The write declared an effect but made none this time: its result offers still stand.
      cold();
      return data;
    }
    if (!tracked) writes.generation++;
    try {
      const effects = change
        ? collectMutationChangeEffects(store, runtime, baseKey, change, localOrigin)
        : [];
      await runScopeEffects(client, store, runtime, baseKey, effects, {
        hintMatch: invalidations.length ? hintPredicate(baseKey, ids, invalidations) : undefined,
        beforeInvalidate: (matches, applied) => {
          // A pass that must resync the scope lost events; no inline slot can be trusted fresh.
          if (effects.some((e) => e.kind === "resync-all")) return;
          for (const slot of refreshed) {
            const entry = entries[slot.index - asks.length];
            if (!entry || writes.generation !== generation) continue;
            try {
              if (
                applyRefreshedSlot(
                  client,
                  store,
                  runtime,
                  entry,
                  slot,
                  baseKey,
                  providers,
                  matches,
                  change,
                  dispatchEpochGen,
                )
              ) {
                applied.add(entry.query);
              }
            } catch (err) {
              report(err);
            }
          }
          cold(matches, applied);
        },
      });
    } catch (err) {
      report(err);
    }
    return data;
  } finally {
    if (tracked) {
      writes.active--;
      store.inFlightLocalWrites = Math.max(0, store.inFlightLocalWrites - 1);
      if (store.inFlightLocalWrites === 0 && store.deferred.size) {
        const pending = [...store.deferred.entries()];
        store.deferred.clear();
        for (const [scopeKey, value] of pending) {
          if (!Array.isArray(value)) {
            void runScopeEffects(client, store, value.runtime, value.baseKey, [
              scopeKey
                ? { kind: "resync-all", scope: scopeKey }
                : { kind: "invalidate-tags", scope: undefined, tags: ["*"], origin: REMOTE },
            ]).catch(report);
          } else {
            for (const item of value) {
              void applyChangeFeedEvent(client, item.runtime, item.baseKey, item.event).catch(
                report,
              );
            }
          }
        }
      }
    }
  }
}

export type { AttachChangeFeedOptions };

interface FeedLeaseRecord {
  onEvent?: ((event: ChangeFeedEvent) => void) | undefined;
  onError?: ((error: RspcError<unknown, unknown>) => void) | undefined;
  deferDispose: boolean;
  getRuntime?: (() => ClientRuntime) | undefined;
}

class SharedChangeFeed {
  private readonly leases = new Set<FeedLeaseRecord>();
  private readonly listeners = new Set<() => void>();
  private snapshot: ChangeFeedSnapshot = Object.freeze({
    status: "connecting",
    scope: undefined,
    error: null,
    failureCount: 0,
    resyncCount: 0,
  });
  private activeSub: Unsubscribable | undefined;
  private boundScope: string | undefined;
  private tentativeScope: string | undefined;
  private activeConnId = 0;
  private connectionGen = 0;
  private teardownScheduled = false;
  private disposed = false;

  constructor(
    private readonly client: QueryClient,
    private readonly runtime: ClientRuntime,
    private readonly baseKey: readonly unknown[],
    private readonly identityKey: string,
    private readonly options: AttachChangeFeedOptions | undefined,
    private readonly onDispose: () => void,
  ) {}

  acquire(lease: FeedLeaseRecord): ChangeFeedHandle {
    this.leases.add(lease);
    this.teardownScheduled = false;
    if (!this.activeSub && !this.disposed) {
      this.openConnection();
    }

    let released = false;
    return {
      getSnapshot: () => this.snapshot,
      subscribe: (listener) => {
        this.listeners.add(listener);
        return () => {
          this.listeners.delete(listener);
        };
      },
      reconnect: () => {
        if (released || this.disposed) return;
        this.reconnect();
      },
      unsubscribe: () => {
        if (released) return;
        released = true;
        this.leases.delete(lease);
        if (this.leases.size === 0) {
          if (lease.deferDispose) {
            if (!this.teardownScheduled) {
              this.teardownScheduled = true;
              queueMicrotask(() => {
                if (!this.teardownScheduled || this.leases.size > 0) return;
                this.dispose();
              });
            }
          } else {
            this.teardownScheduled = false;
            this.dispose();
          }
        }
      },
    };
  }

  private setSnapshot(next: Partial<ChangeFeedSnapshot>) {
    const prev = this.snapshot;
    const updated: ChangeFeedSnapshot = Object.freeze({
      status: next.status ?? prev.status,
      scope: "scope" in next ? next.scope : prev.scope,
      error: "error" in next ? (next.error ?? null) : prev.error,
      failureCount: next.failureCount ?? prev.failureCount,
      resyncCount: next.resyncCount ?? prev.resyncCount,
    });
    if (
      updated.status === prev.status &&
      updated.scope === prev.scope &&
      updated.error === prev.error &&
      updated.failureCount === prev.failureCount &&
      updated.resyncCount === prev.resyncCount
    ) {
      return;
    }
    this.snapshot = updated;
    for (const listener of Array.from(this.listeners)) {
      try {
        listener();
      } catch (err) {
        report(err);
      }
    }
  }

  private closeActiveSub() {
    const store = getFreshnessStore(this.client, this.runtime);
    const prevTarget = this.boundScope ?? this.tentativeScope;
    if (prevTarget && this.activeConnId) store.markFeedDisconnect(prevTarget, this.activeConnId);
    const sub = this.activeSub;
    this.activeSub = undefined;
    this.activeConnId = 0;
    this.boundScope = undefined;
    this.tentativeScope = undefined;
    sub?.unsubscribe();
  }

  private reconnect() {
    if (this.disposed || this.leases.size === 0) return;
    this.closeActiveSub();
    this.setSnapshot({ status: "connecting", error: null, failureCount: 0 });
    this.openConnection();
  }

  private openConnection() {
    if (this.disposed || this.leases.size === 0) return;
    if (!this.runtime.changeFeed) {
      throw new TypeError(
        'Live change feeds require `changeFeed: changeFeed()` from "@rspc/client/sse" on httpTransport().',
      );
    }
    const gen = ++this.connectionGen;
    const store = getFreshnessStore(this.client, this.runtime);
    let activeConnId = 0;
    let boundScope: string | undefined;
    let tentativeScope: string | undefined;
    let attachStartEpochGen = store.epochGeneration;
    let lastRequestedAfter: string | undefined;

    const recordConnect = (attempt: number) => {
      activeConnId = ++store.feedGeneration;
      this.activeConnId = activeConnId;
      attachStartEpochGen = store.epochGeneration;
      const targetScope = boundScope ?? tentativeScope ?? store.tentativeScopeFor(this.identityKey);
      if (!boundScope) {
        tentativeScope = targetScope;
        this.tentativeScope = targetScope;
      }
      lastRequestedAfter = targetScope ? store.reconnectAfterRev(targetScope) : undefined;
      if (targetScope) {
        store.markFeedConnect(
          targetScope,
          activeConnId,
          attempt,
          lastRequestedAfter,
          attachStartEpochGen,
        );
      } else {
        store.epochGeneration++;
      }
      return lastRequestedAfter;
    };

    recordConnect(0);
    let connectAttempt = 0;
    const resolveAfter = () => {
      const attempt = connectAttempt++;
      return attempt === 0 ? lastRequestedAfter : recordConnect(attempt);
    };

    const onEvent = (ev: ChangeFeedEvent) => {
      if (this.disposed || gen !== this.connectionGen) return;
      const eventScope = ev.type === "change" ? ev.event.scope : ev.scope || undefined;
      if (!boundScope && eventScope) {
        if (tentativeScope && tentativeScope !== eventScope) {
          store.markFeedDisconnect(tentativeScope, activeConnId);
        }
        if (tentativeScope !== eventScope) {
          store.markFeedConnect(
            eventScope,
            activeConnId,
            Math.max(0, connectAttempt - 1),
            tentativeScope ? undefined : lastRequestedAfter,
            attachStartEpochGen,
          );
        }
        boundScope = eventScope;
        this.boundScope = eventScope;
        store.scopeByIdentity.set(this.identityKey, eventScope);
        tentativeScope = undefined;
        this.tentativeScope = undefined;
      }
      const connId =
        boundScope && eventScope && eventScope !== boundScope ? undefined : activeConnId;

      if (ev.type === "resync") {
        this.setSnapshot({
          status: "resyncing",
          scope: eventScope ?? this.snapshot.scope,
          error: null,
          failureCount: 0,
          resyncCount: this.snapshot.resyncCount + 1,
        });
      }

      void (async () => {
        try {
          await applyChangeFeedEvent(this.client, this.runtime, this.baseKey, ev, connId);
          if (this.disposed || gen !== this.connectionGen) return;
          if (ev.type === "ready" || ev.type === "resync") {
            this.setSnapshot({
              status: "live",
              scope: eventScope ?? this.snapshot.scope,
              error: null,
              failureCount: 0,
            });
          }
        } catch (err) {
          report(err);
        }
      })();

      this.notifyLeases((lease) => lease.onEvent?.(ev));
    };

    const onError = (err: RspcError<unknown, unknown>) => {
      if (this.disposed || gen !== this.connectionGen) return;
      this.setSnapshot({ error: err });
      this.notifyLeases((lease) => lease.onError?.(err));
    };

    const onState = (state: FeedTransportState) => {
      if (this.disposed || gen !== this.connectionGen) return;
      if (state.type === "connecting") {
        if (state.attempt === 0 && this.snapshot.status === "idle") {
          this.setSnapshot({ status: "connecting" });
        }
        return;
      }
      const errField = isRspcError(state.error) ? { error: state.error } : {};
      this.setSnapshot({
        status: state.type === "retrying" ? "reconnecting" : "error",
        failureCount:
          this.snapshot.failureCount + (state.type === "retrying" || state.error ? 1 : 0),
        ...errField,
      });
    };

    const resolveLatestContext = () => {
      let rt = this.runtime;
      for (const lease of this.leases) {
        if (lease.getRuntime) rt = lease.getRuntime();
      }
      const bound = rt.boundContext();
      const extra =
        typeof this.options?.context === "function"
          ? this.options.context()
          : this.options?.context;
      return Object.keys(bound).length > 0 || extra ? { ...bound, ...extra } : undefined;
    };

    this.activeSub = this.runtime.changeFeed({
      ...this.options,
      context: resolveLatestContext,
      after: resolveAfter,
      onEvent,
      onError,
      onState,
    });
  }

  private notifyLeases(fn: (lease: FeedLeaseRecord) => void) {
    for (const lease of Array.from(this.leases)) {
      try {
        fn(lease);
      } catch (err) {
        report(err);
      }
    }
  }

  private dispose() {
    if (this.disposed) return;
    this.disposed = true;
    this.connectionGen++;
    this.closeActiveSub();
    this.listeners.clear();
    this.onDispose();
  }
}

const feedRegistry = new WeakMap<QueryClient, WeakMap<object, Map<string, SharedChangeFeed>>>();

/**
 * Acquire a ref-counted live change-feed handle shared per
 * `(queryClient, client root, baseKey, public context IDs, url, credentials)`.
 */
export function acquireSharedChangeFeed(
  client: QueryClient,
  runtime: ClientRuntime,
  baseKey: readonly unknown[],
  options?: AttachChangeFeedOptions,
  deferDispose = false,
  getRuntime?: () => ClientRuntime,
): ChangeFeedHandle {
  if (!runtime.changeFeed) {
    throw new TypeError(
      'Live change feeds require `changeFeed: changeFeed()` from "@rspc/client/sse" on httpTransport().',
    );
  }
  const extraCtx = typeof options?.context === "function" ? options.context() : options?.context;
  const boundIds = extractContextIds(
    extraCtx ? { ...runtime.boundContext(), ...extraCtx } : runtime.boundContext(),
  );
  const identityKey = hashKey([baseKey, boundIds ?? null]);
  const key = hashKey([
    baseKey,
    boundIds ?? null,
    options?.url ?? null,
    options?.credentials ?? null,
  ]);

  let byRoot = feedRegistry.get(client);
  if (!byRoot) {
    byRoot = new WeakMap();
    feedRegistry.set(client, byRoot);
  }
  let byIdentity = byRoot.get(runtime.root);
  if (!byIdentity) {
    byIdentity = new Map();
    byRoot.set(runtime.root, byIdentity);
  }
  let shared = byIdentity.get(key);
  if (!shared) {
    const mapRef = byIdentity;
    shared = new SharedChangeFeed(client, runtime, baseKey, identityKey, options, () => {
      if (mapRef.get(key) === shared) mapRef.delete(key);
    });
    byIdentity.set(key, shared);
  }
  return shared.acquire({
    onEvent: options?.onEvent,
    onError: options?.onError,
    deferDispose,
    getRuntime: getRuntime ?? (() => runtime),
  });
}

/** Apply an out-of-band or SSE [`ChangeFeedEvent`] directly into a TanStack `QueryClient`. */
export async function applyChangeFeedEvent(
  client: QueryClient,
  runtime: ClientRuntime,
  baseKey: readonly unknown[],
  feedEvent: ChangeFeedEvent,
  connId?: number,
): Promise<void> {
  const store = getFreshnessStore(client, runtime);
  let effects: readonly ScopeEffect[];
  switch (feedEvent.type) {
    case "ready":
      effects =
        feedEvent.scope && feedEvent.rev
          ? store.applyReady(feedEvent.scope, feedEvent.rev, {
              connId,
              hasHydratedQueries: store.hasHydratedQueries(runtime, baseKey),
            })
          : [];
      break;
    case "resync":
      effects = feedEvent.scope ? store.applyResync(feedEvent.scope, feedEvent.rev, connId) : [];
      break;
    case "change": {
      const change = feedEvent.event;
      // Any concurrent SSE eviction (versioned or unversioned) invalidates in-flight inline
      // offers so an unversioned or cold slot can never resurrect an evicted entry.
      const writes = runtime.writes.get(client);
      if (writes && change.evict.length > 0) {
        writes.generation++;
      }
      if (store.inFlightLocalWrites > 0 && change.evict.length === 0) {
        store.deferFeedEvent(change.scope, {
          runtime,
          baseKey,
          event: feedEvent,
        });
        return;
      }
      effects = store.applyChange(
        change.scope,
        change,
        { kind: "remote" },
        {
          connId,
          hasHydratedQueries: store.hasHydratedQueries(runtime, baseKey),
        },
      );
      break;
    }
    default:
      return assertNever(feedEvent);
  }
  if (effects.length) {
    await runScopeEffects(client, store, runtime, baseKey, effects);
  }
}
