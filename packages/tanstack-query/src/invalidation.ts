import {
  type CallOptions,
  type ChangeEvent,
  type ChangeFeedEvent,
  type ClientRuntime,
  type HeadersRecord,
  isRspcError,
  type MutationAttempt,
  parseChangeFeedEvent,
  parseRevision,
  type QueryFreshness,
  type RefreshedEntry,
  type RefreshRequest,
  type RspcError,
  RspcTransportError,
  type Unsubscribable,
} from "@rspc/client";
import { hashKey, type InfiniteData, type Query, type QueryClient } from "@tanstack/query-core";

import {
  type AttachChangeFeedOptions,
  type ChangeFeedHandle,
  type ChangeFeedSnapshot,
  type ExecuteMutationParams,
  IDLE_CHANGE_FEED_SNAPSHOT,
  invalidateMatchedQueries,
  namespaceQueryPredicate,
  type QueryOwner,
  report,
} from "./engine";
import {
  assertNever,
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

export { isSameCacheValue };

const DEFAULT_MAX_INFINITE_SFM_PAGES = 5;
const REMOTE: ChangeOrigin = { kind: "remote" };
const MAX_DEFERRED_EVENTS_PER_SCOPE = 128;

interface DeferredFeedItem {
  runtime: ClientRuntime;
  baseKey: readonly unknown[];
  event: ChangeFeedEvent;
}

interface ActiveReconcile {
  readonly scope: string | undefined;
  readonly epoch: string | undefined;
  readonly seq: number | undefined;
  readonly resync: boolean;
  readonly promise: Promise<void>;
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
  /** Maps feed identity key (`[baseKey, path, boundContextIds]`) to its observed server scope. */
  readonly scopeByIdentity = new Map<string, string>();
  /** Unified per-Query WeakMap (committed + staged): zero string-hash drift or leaks. */
  readonly entries = new WeakMap<Query, QueryEntry>();
  /** Ambiguous queries mapped to affected scopes (`undefined` = any scope). */
  readonly ambiguous = new WeakMap<Query, ReadonlySet<string> | undefined>();
  readonly clearOnResyncFailure = new WeakSet<Query>();
  readonly fetched = new WeakSet<Query>();
  readonly maxAgeTimers = new WeakMap<Query, ReturnType<typeof setTimeout>>();
  epochGeneration = 0;
  feedGeneration = 0;
  inFlightLocalWrites = 0;
  readonly activeReconciles = new Set<ActiveReconcile>();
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
        this.clearOnResyncFailure.delete(query);
        this.fetched.delete(query);
        return;
      }
      if (event.type !== "updated") return;

      switch (event.action.type) {
        case "error": {
          this.clearStaged(query);
          if (this.clearOnResyncFailure.has(query)) this.clearUnverifiedData(query);
          return;
        }
        case "setState": {
          if (!Object.hasOwn(event.action.state, "data")) return;
          const entry = this.entries.get(query);
          if (!entry) return;
          entry.staged = undefined;
          if (
            entry.committed.kind !== "fresh" ||
            !Object.is(entry.committed.lastKnownData, query.state.data)
          ) {
            entry.committed = transitionManualWrite(entry.committed, query.state.data);
          }
          return;
        }
        case "failed":
        case "pause":
          // Preserve staged pages across TanStack's retryable `failed` action,
          // but never hold unverified post-resync data across retry backoff or pause.
          if (this.clearOnResyncFailure.has(query)) this.clearUnverifiedData(query);
          return;
        case "fetch": {
          // TanStack only dispatches `"fetch"` on a new fetch attempt (never on retries).
          this.fetched.delete(query);
          this.clearStaged(query);
          return;
        }
        case "success": {
          const ranQueryFn = this.fetched.has(query);
          this.fetched.delete(query);
          const entry = this.entries.get(query);
          if (!event.action.manual) {
            // Observers run synchronously before cache listeners and may already have
            // replaced `query.state.data`; never certify a superseded value.
            if (!Object.is(event.action.data, query.state.data)) {
              if (entry) entry.staged = undefined;
              return;
            }
            this.clearOnResyncFailure.delete(query);
            if (entry?.staged) {
              const staged = entry.staged;
              entry.staged = undefined;
              if (staged.promise === query.promise) {
                const committed = this.commitStagedMeta(query, entry.committed, staged);
                if (committed) {
                  this.setFreshCommitted(query, committed);
                  return;
                }
                if (
                  staged.infinite &&
                  (staged.pages.some((p) => p.fresh) || entry.committed.kind === "fresh")
                ) {
                  const scopes = new Set<string>();
                  const prevScope = committedScope(entry.committed);
                  if (prevScope) scopes.add(prevScope);
                  for (const p of staged.pages) if (p.fresh?.scope) scopes.add(p.fresh.scope);
                  this.markUncertified(query, scopes.size ? scopes : undefined);
                  return;
                }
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
              this.demoteHydrated(query);
            }
            return;
          }
          if (entry) {
            entry.staged = undefined;
            entry.committed = transitionManualWrite(entry.committed, query.state.data);
          }
          return;
        }
        case "invalidate":
        case "continue":
          return;
        default:
          return assertNever(event.action);
      }
    });
  }

  private commitStagedMeta(
    query: Query,
    prev: CommittedMeta,
    staged: StagedFetch,
  ): FreshCommitted | undefined {
    if (staged.signal?.aborted) return undefined;
    if (!staged.infinite) {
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
    if (!staged.pages.length) return undefined;
    const infData = query.state.data as InfiniteData<unknown> | undefined;
    if (!infData?.pageParams?.length || infData.pages.length !== infData.pageParams.length)
      return undefined;
    const stagedByHash = new Map(staged.pages.map((p) => [p.paramHash, p]));
    const prevInf =
      prev.kind === "fresh" ? (prev.lastKnownData as InfiniteData<unknown> | undefined) : undefined;
    const prevPages =
      prev.kind === "fresh" &&
      prev.pageFreshByParam &&
      prevInf?.pageParams &&
      prevInf.pages &&
      prevInf.pageParams.length === prevInf.pages.length
        ? new Map(prevInf.pageParams.map((p, i) => [hashKey([p]), prevInf.pages[i]]))
        : undefined;

    // Single pass over the loaded window: require unique param hashes and either a fresh
    // staged certificate or a demonstrably unchanged retained page from `prev`.
    const pageFreshByParam = new Map<string, QueryFreshness>();
    let first: QueryFreshness | undefined;
    let min: ReturnType<typeof parseRevision>;
    let rev: string | undefined;
    let maxAgeMs: number | undefined;
    const tags = new Set<string>();
    for (let i = 0; i < infData.pageParams.length; i++) {
      const hash = hashKey([infData.pageParams[i]]);
      if (pageFreshByParam.has(hash)) return undefined;
      const item = stagedByHash.get(hash);
      let page: QueryFreshness | undefined;
      if (item) {
        if (!item.fresh) return undefined;
        page = { ...item.fresh, tags: item.effectiveTags };
      } else if (
        prev.kind === "fresh" &&
        prevPages?.has(hash) &&
        isSameCacheValue(prevPages.get(hash), infData.pages[i])
      ) {
        page = prev.pageFreshByParam?.get(hash);
      }
      if (!page) return undefined;
      pageFreshByParam.set(hash, page);
      const parsed = parseRevision(page.rev);
      if (!first) {
        first = page;
        min = parsed;
        rev = page.rev;
      }
      if (
        page.scope !== first.scope ||
        parsed?.epoch !== min?.epoch ||
        (page.rev !== undefined && (!parsed || !page.scope))
      )
        return undefined;
      if (parsed && min && parsed.seq < min.seq) {
        min = parsed;
        rev = page.rev;
      }
      for (const tag of page.tags) tags.add(tag);
      if (page.maxAgeMs !== undefined) maxAgeMs = Math.min(maxAgeMs ?? Infinity, page.maxAgeMs);
    }
    return first
      ? {
          kind: "fresh",
          scope: first.scope,
          rev,
          tags: [...tags],
          pageFreshByParam,
          maxAgeMs,
          lastKnownData: query.state.data,
        }
      : undefined;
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
      fresh: QueryFreshness | undefined;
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
      if (!item.fresh) return;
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
    if (prev?.infinite && prev.signal === item.signal && prev.promise === promise) {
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
    this.clearOnResyncFailure.delete(query);
    this.entries.set(query, { committed, staged: undefined });
    this.scheduleMaxAge(query, committed.maxAgeMs);
  }

  demoteHydrated(query: Query) {
    this.clearMaxAgeTimer(query);
    this.entries.set(query, { committed: { kind: "hydrated" } });
  }

  markUncertified(query: Query, scopes?: ReadonlySet<string>) {
    this.ambiguous.set(query, scopes);
    this.demoteHydrated(query);
  }

  markEvicted(query: Query, keepObserved: boolean) {
    this.clearMaxAgeTimer(query);
    this.ambiguous.delete(query);
    this.clearOnResyncFailure.delete(query);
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

  clearUnverifiedData(query: Query) {
    this.clearOnResyncFailure.delete(query);
    if (query.state.data === undefined) return;
    this.markEvicted(query, query.getObserversCount() > 0);
    query.setState({
      data: undefined,
      dataUpdatedAt: 0,
      ...(query.state.status === "error" ? {} : { status: "pending", error: null }),
      isInvalidated: true,
    });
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
      // An ambiguous window that may belong to this scope could hold an older page
      // even when other queries have newer, well-formed certificates.
      if (this.ambiguous.has(query) && query.state.data !== undefined) {
        const scopes = this.ambiguous.get(query);
        if (!scopes || scopes.has(scope)) return 0;
      }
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
      if (res.nextMachine.phase || res.nextMachine.connections.length) {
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
  ): { readonly decision: QueryEvalDecision; readonly effects: readonly ScopeEffect[] } {
    const res = this.dispatchScope(scope, {
      kind: "query-response",
      scope,
      rev,
      tags,
      fetchStartEpochGen,
    });
    return { decision: res.decision ?? { kind: "accept" }, effects: res.effects };
  }

  isResponseStale(
    scope: string,
    rev: string,
    tags: readonly string[],
    fetchStartEpochGen = Number.MAX_SAFE_INTEGER,
  ): boolean {
    return isQueryRevStale(this.machines.get(scope)?.phase, rev, tags, fetchStartEpochGen);
  }

  private cachedMinFor(scope: string | undefined, rev: string | undefined): number | undefined {
    const parsed = scope !== undefined ? parseRevision(rev) : undefined;
    return scope !== undefined && parsed
      ? this.minCachedSeqInScope(scope, parsed.epoch)
      : undefined;
  }

  applyReady(
    scope: string,
    rev: string,
    opts: {
      connId: number | undefined;
      hasHydratedQueries: boolean;
    },
  ): readonly ScopeEffect[] {
    return this.dispatchScope(scope, {
      kind: "ready",
      connId: opts.connId,
      scope,
      rev,
      cachedMinSeq: this.cachedMinFor(scope, rev),
      hasHydratedQueries: opts.hasHydratedQueries,
    }).effects;
  }

  applyResync(scope: string, rev: string, connId: number | undefined): readonly ScopeEffect[] {
    return this.dispatchScope(scope, {
      kind: "resync",
      connId,
      scope,
      rev,
      cachedMinSeq: this.cachedMinFor(scope, rev),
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
    return this.dispatchScope(scope, {
      kind: "change",
      connId: opts.connId,
      scope,
      change,
      origin,
      cachedMinSeq: this.cachedMinFor(scope, change.rev),
      hasHydratedQueries: opts.hasHydratedQueries,
    }).effects;
  }

  trackReconcile(meta: Omit<ActiveReconcile, "promise">, run: () => Promise<void>): Promise<void> {
    const promise = run();
    const entry: ActiveReconcile = { ...meta, promise };
    this.activeReconciles.add(entry);
    void promise.finally(() => {
      this.activeReconciles.delete(entry);
    });
    return promise;
  }

  async waitForReconcile(scope: string | undefined, revStr: string | undefined): Promise<void> {
    const rev = parseRevision(revStr);
    const pending: Promise<void>[] = [];
    for (const entry of this.activeReconciles) {
      if (entry.scope !== undefined && scope !== undefined && entry.scope !== scope) continue;
      if (
        entry.resync ||
        !rev ||
        entry.epoch === undefined ||
        (entry.epoch === rev.epoch && (entry.seq === undefined || entry.seq >= rev.seq))
      ) {
        pending.push(entry.promise.catch(() => undefined));
      }
    }
    if (pending.length) await Promise.all(pending);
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

/** Only return an ETag when `query.state.data` is still the exact certified value. */
function liveEtag(
  query: Query | undefined,
  committed: CommittedMeta,
  pageParamHash?: string,
): string | undefined {
  return query && committed.kind === "fresh" && Object.is(committed.lastKnownData, query.state.data)
    ? conditionalEtagFor(committed, pageParamHash)
    : undefined;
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
        ? liveEtag(query, committed, infinite ? pageParamHash : undefined)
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
      const { decision, effects } = store.evaluateQuery(
        fresh.scope,
        fresh.rev,
        effectiveTags,
        epochGenBefore,
      );
      switch (decision.kind) {
        case "reject-stale":
          if (attempt < 2) continue;
          throw new RspcTransportError("rspc query returned causally stale data after retries");
        case "accept-new-epoch": {
          const cur = resolveExecutingQuery(client, store, queryKey);
          void runScopeEffects(client, store, runtime, baseKey, effects, { exclude: cur }).catch(
            report,
          );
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
        staged.pages.some(
          (p) =>
            p.fresh?.scope !== undefined &&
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

    if (
      res.unchanged &&
      (existingValue === undefined ||
        expectedEtag === undefined ||
        res.fresh?.etag !== expectedEtag)
    ) {
      if (attempt < 2) continue;
      throw new RspcTransportError(
        "rspc conditional query returned unchanged without matching cached validator",
      );
    }
    if (fresh || infinite) {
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
    const items = staged.infinite ? staged.pages : [staged.single];
    for (const item of items) {
      hasStaged = true;
      tags = mergeTags(tags, item.effectiveTags);
      stagedScope ??= item.fresh?.scope;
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
  ids: Ids | undefined,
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
  // Match canonical public context IDs, like TanStack cache keys: every ID the query
  // declares (an explicit `null` included, which absence does not match) must be equal.
  const belongs = (owner: Owner | undefined) =>
    owner?.runtime.root === runtime.root &&
    owner.queryHash === query.queryHash &&
    hashKey([...baseKey, ...owner.request.path]) === hashKey(query.queryKey.slice(0, -1)) &&
    Object.entries(owner.contextIds ?? {}).every(
      ([k, id]) => ids !== undefined && Object.hasOwn(ids, k) && ids[k] === id,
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
  ids: Ids | undefined,
  maxCandidates?: number,
  maxInfinitePages = DEFAULT_MAX_INFINITE_SFM_PAGES,
): SnapshotEntry[] {
  try {
    return client
      .getQueryCache()
      .getAll()
      .flatMap((query): SnapshotEntry[] => {
        const owner = eligible(query, runtime, baseKey, ids);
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
            committed.kind === "fresh" && committed.pageFreshByParam?.size
              ? data.pageParams.map((p) => liveEtag(query, committed, hashKey([p])) ?? null)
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
        const etag = liveEtag(query, committed);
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

function applyRefreshedSlot(
  client: QueryClient,
  store: FreshnessStore,
  runtime: ClientRuntime,
  entry: SnapshotEntry,
  slot: RefreshedEntry,
  baseKey: readonly unknown[],
  ids: Ids | undefined,
  matches: (query: Query) => boolean,
  mutationChange: ChangeEvent | undefined,
  dispatchEpochGen: number,
): boolean {
  const { query, state, owner } = entry;
  if (
    client.getQueryCache().get(query.queryHash) !== query ||
    query.state !== state ||
    !matches(query) ||
    !eligible(query, runtime, baseKey, ids)
  ) {
    return false;
  }
  const prevScope = committedScope(store.getCommitted(query));
  if (mutationChange?.scope) {
    if (slot.fresh?.scope !== mutationChange.scope) {
      return false;
    }
    const mutRev = mutationChange.rev ? parseRevision(mutationChange.rev) : undefined;
    if (mutRev) {
      const slotRev = slot.fresh.rev ? parseRevision(slot.fresh.rev) : undefined;
      if (!slotRev || slotRev.epoch !== mutRev.epoch || slotRev.seq < mutRev.seq) {
        return false;
      }
    }
  } else if (prevScope && slot.fresh?.scope && slot.fresh.scope !== prevScope) {
    return false;
  }
  const effectiveTags = mergeTags(slot.fresh?.tags, queryStaticReads(runtime, owner.request.path));
  if (slot.fresh?.scope && slot.fresh.rev) {
    const slotRev = parseRevision(slot.fresh.rev);
    const phaseEpoch = store.getScopeMachine(slot.fresh.scope)?.phase?.epoch;
    if (
      (phaseEpoch !== undefined && slotRev && phaseEpoch !== slotRev.epoch) ||
      store.isResponseStale(slot.fresh.scope, slot.fresh.rev, effectiveTags, dispatchEpochGen)
    ) {
      return false;
    }
  }

  const commitSlot = (
    nextData: unknown,
    writeData: boolean,
    pageFreshByParam?: ReadonlyMap<string, QueryFreshness>,
  ) => {
    if (writeData) {
      // Observers run synchronously inside setData and may replace the value
      // (or start another read) before the cache even notifies this store.
      store.demoteHydrated(query);
      const written = query.setData(nextData, { manual: true });
      if (
        client.getQueryCache().get(query.queryHash) !== query ||
        query.state.dataUpdateCount !== state.dataUpdateCount + 1 ||
        !Object.is(query.state.data, written) ||
        !isSameCacheValue(written, nextData)
      )
        return true;
    }
    if (slot.fresh) {
      if (slot.fresh.scope && slot.fresh.rev) {
        store.evaluateQuery(slot.fresh.scope, slot.fresh.rev, effectiveTags, dispatchEpochGen);
      }
      store.setFreshCommitted(query, {
        kind: "fresh",
        scope: slot.fresh.scope ?? prevScope,
        rev: slot.fresh.rev,
        tags: effectiveTags,
        etag: slot.fresh.etag,
        pageFreshByParam,
        maxAgeMs: slot.fresh.maxAgeMs,
        lastKnownData: query.state.data,
      });
    }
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
    const seenParams = new Set<string>();
    const pageFresh = new Map<string, QueryFreshness>();
    for (let i = 0; i < slot.pages.length; i++) {
      const pageSlot = slot.pages[i];
      if (!pageSlot) return false;
      const param =
        i === 0
          ? prevData.pageParams[0]
          : owner.getNextPageParam(pages[i - 1], pages, pageParams[i - 1], pageParams);
      if (i > 0 && (param === undefined || param === null)) return false;
      const paramHash = hashKey([param]);
      if (seenParams.has(paramHash)) return false;
      seenParams.add(paramHash);
      pageParams.push(param);
      if (pageSlot.unchanged) {
        if (
          i >= prevData.pages.length ||
          (i > 0 && paramHash !== hashKey([prevData.pageParams[i]])) ||
          !pageSlot.etag ||
          entry.request.etags?.[i] !== pageSlot.etag
        ) {
          return false;
        }
        pages.push(prevData.pages[i]);
      } else {
        pages.push(pageSlot.data);
      }
      // Inline reads carry one conservative certificate for the whole window.
      if (slot.fresh)
        pageFresh.set(paramHash, {
          ...slot.fresh,
          tags: effectiveTags,
          etag: pageSlot.etag,
        });
    }
    return commitSlot({ pages, pageParams }, true, slot.fresh ? pageFresh : undefined);
  }

  if (slot.unchanged) {
    if (!slot.fresh?.etag || entry.request.etag !== slot.fresh.etag) return false;
    return commitSlot(query.state.data, false);
  }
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
    beforeInvalidate?: (matches: (q: Query) => boolean, applied: Set<Query>) => void;
  },
): Promise<void> {
  const applied = new Set<Query>(opts?.exclude ? [opts.exclude] : []);
  const toEvict: Query[] = [];
  const toResyncClear: Query[] = [];
  const toDropInactive: Query[] = [];
  const toInvalidate = new Set<Query>();

  for (const query of client.getQueryCache().getAll()) {
    if (applied.has(query)) continue;
    const deps = effects.length ? resolveQueryDeps(store, runtime, baseKey, query) : undefined;
    const cls = deps ? classifyQueryEffects(deps, effects) : "none";
    if (cls === "evict") {
      toEvict.push(query);
    } else if (cls === "resync-clear") {
      if (query.getObserversCount() === 0) toDropInactive.push(query);
      else if (
        !query.isActive() ||
        query.isStatic() ||
        query.state.status === "error" ||
        query.state.fetchStatus === "paused"
      ) {
        toEvict.push(query);
      } else {
        store.clearOnResyncFailure.add(query);
        toResyncClear.push(query);
        toInvalidate.add(query);
      }
    } else if (cls === "resync") {
      if (query.getObserversCount() === 0) toDropInactive.push(query);
      else toInvalidate.add(query);
    } else if (cls === "invalidate") {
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
  if (toResyncClear.length) {
    for (const q of toResyncClear) {
      if (
        client.getQueryCache().get(q.queryHash) === q &&
        store.clearOnResyncFailure.has(q) &&
        q.state.fetchStatus !== "fetching"
      ) {
        store.clearUnverifiedData(q);
      }
    }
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
    if (overflowed) effects.push({ kind: "resync-all", scope: change.scope, clearBelow: "all" });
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
export async function executeMutation({
  runtime,
  client,
  baseKey,
  mode,
  target,
  send,
  onAttempt,
  onRefreshed,
}: ExecuteMutationParams): Promise<MutationAttempt> {
  const ids = runtime.context.select(target).ids;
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
          ids,
          mode.maxCandidates,
          mode.maxInfinitePages ?? DEFAULT_MAX_INFINITE_SFM_PAGES,
        )
      : [];
    const attempt = await send(
      offer && entries.length ? { ...mode, refresh: entries.map((e) => e.request) } : undefined,
    );
    onAttempt?.(attempt);
    if (!attempt.ok) {
      const { change, unanswered } = attempt;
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
          const parsed = parseRevision(change.rev);
          await store.trackReconcile(
            {
              scope: change.scope,
              epoch: parsed?.epoch,
              seq: parsed?.seq,
              resync: effects.some((e) => e.kind === "resync-all"),
            },
            () => runScopeEffects(client, store, runtime, baseKey, effects),
          );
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
      return attempt;
    }
    const { refreshed, change } = attempt.value;
    if (!change) return attempt;
    if (!tracked) writes.generation++;
    try {
      const effects = collectMutationChangeEffects(store, runtime, baseKey, change, localOrigin);
      const parsed = parseRevision(change.rev);
      await store.trackReconcile(
        {
          scope: change.scope,
          epoch: parsed?.epoch,
          seq: parsed?.seq,
          resync: effects.some((e) => e.kind === "resync-all"),
        },
        () =>
          runScopeEffects(client, store, runtime, baseKey, effects, {
            beforeInvalidate: (matches, applied) => {
              // A pass that must resync the scope lost events; no inline slot can be trusted fresh.
              if (effects.some((e) => e.kind === "resync-all")) return;
              for (const slot of refreshed) {
                const entry = entries[slot.index];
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
                      ids,
                      matches,
                      change,
                      dispatchEpochGen,
                    )
                  ) {
                    applied.add(entry.query);
                    onRefreshed?.(entry.query);
                  }
                } catch (err) {
                  report(err);
                }
              }
            },
          }),
      );
    } catch (err) {
      report(err);
    }
    return attempt;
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
                ? { kind: "resync-all", scope: scopeKey, clearBelow: "all" }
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

const DEFAULT_RECONNECT_BASE_MS = 250;
const DEFAULT_RECONNECT_MAX_MS = 30_000;
const MAX_SAFE_TIMER_MS = 2_147_483_647;

function defaultFeedBackoff(attempt: number): number {
  const exp = Math.min(
    DEFAULT_RECONNECT_MAX_MS,
    DEFAULT_RECONNECT_BASE_MS * 2 ** Math.min(attempt, 10),
  );
  return Math.round(exp * (0.75 + Math.random() * 0.25));
}

function isDefaultTerminalStatus(status: number): boolean {
  return status >= 400 && status < 500 && status !== 408 && status !== 429;
}

interface FeedLeaseRecord {
  onEvent?: ((event: ChangeFeedEvent) => void) | undefined;
  onError?: ((error: RspcError<unknown, unknown>) => void) | undefined;
  getReconnect?: (() => AttachChangeFeedOptions["reconnect"]) | undefined;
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
  private retryTimer: ReturnType<typeof setTimeout> | undefined;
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
    private readonly path: readonly string[],
    private readonly identityKey: string,
    private readonly options: AttachChangeFeedOptions | undefined,
    private readonly onDispose: () => void,
  ) {}

  acquire(lease: FeedLeaseRecord, signal?: AbortSignal): ChangeFeedHandle {
    if (signal?.aborted) {
      return {
        getSnapshot: () => IDLE_CHANGE_FEED_SNAPSHOT,
        subscribe: () => () => {},
        reconnect: () => {},
        unsubscribe: () => {},
      };
    }

    this.leases.add(lease);
    this.teardownScheduled = false;
    // A connection can already own a scope while its async headers are pending.
    if (!this.activeConnId && !this.retryTimer && !this.disposed) {
      this.openConnection();
    }

    let released = false;
    const release = () => {
      if (released) return;
      released = true;
      signal?.removeEventListener("abort", release);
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
    };
    signal?.addEventListener("abort", release, { once: true });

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
      unsubscribe: release,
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

  private clearRetryTimer() {
    if (this.retryTimer !== undefined) {
      clearTimeout(this.retryTimer);
      this.retryTimer = undefined;
    }
  }

  private closeActiveSub(clearScope = true) {
    this.clearRetryTimer();
    const store = getFreshnessStore(this.client, this.runtime);
    const prevTarget = this.boundScope ?? this.tentativeScope;
    if (prevTarget && this.activeConnId) store.markFeedDisconnect(prevTarget, this.activeConnId);
    const sub = this.activeSub;
    this.activeSub = undefined;
    this.activeConnId = 0;
    if (clearScope) {
      this.boundScope = undefined;
      this.tentativeScope = undefined;
    }
    sub?.unsubscribe();
  }

  private reconnect() {
    if (this.disposed || this.leases.size === 0) return;
    this.closeActiveSub(true);
    this.setSnapshot({ status: "connecting", error: null, failureCount: 0 });
    this.openConnection();
  }

  private latestRuntime(): ClientRuntime {
    let rt = this.runtime;
    for (const lease of this.leases) {
      if (lease.getRuntime) rt = lease.getRuntime();
    }
    return rt;
  }

  private reconnectPolicy(): AttachChangeFeedOptions["reconnect"] {
    for (const lease of this.leases) {
      const policy = lease.getReconnect?.();
      if (policy !== undefined) return policy;
    }
    return this.options?.reconnect;
  }

  private openConnection() {
    if (this.disposed || this.leases.size === 0) return;
    if (!this.runtime.hasSubscriptions) {
      throw new TypeError(
        'Live change feeds require a subscription-capable transport. Configure `subscriptions: subscriptions()` from "@rspc/client/sse" on httpTransport(), or use tauriTransport().',
      );
    }
    const gen = ++this.connectionGen;
    const store = getFreshnessStore(this.client, this.runtime);
    let attempt = 0;
    // Allow one auth-refresh retry on 401 when dynamic headers or context providers exist.
    let authRetried = false;

    const openAttempt = () => {
      if (this.disposed || gen !== this.connectionGen || this.leases.size === 0) return;
      this.clearRetryTimer();
      const attemptNum = attempt;
      const activeConnId = ++store.feedGeneration;
      this.activeConnId = activeConnId;
      const attachStartEpochGen = store.epochGeneration;
      const targetScope =
        this.boundScope ?? this.tentativeScope ?? store.tentativeScopeFor(this.identityKey);
      if (!this.boundScope) {
        this.tentativeScope = targetScope;
      }
      const lastEventId = targetScope ? store.reconnectAfterRev(targetScope) : undefined;
      if (targetScope) {
        store.markFeedConnect(
          targetScope,
          activeConnId,
          attemptNum,
          lastEventId,
          attachStartEpochGen,
        );
      } else {
        store.epochGeneration++;
      }

      if (attemptNum === 0 && this.snapshot.status === "idle") {
        this.setSnapshot({ status: "connecting" });
      }

      const rt = this.latestRuntime();
      const hasDynamicAuth =
        rt.hasDynamicHeaders ||
        typeof this.options?.headers === "function" ||
        rt.context.hasProvider(this.path);
      let attemptEnded = false;

      const finishAttempt = (err: RspcError<unknown, unknown> | null, forceTerminal = false) => {
        if (this.disposed || gen !== this.connectionGen || attemptEnded) return;
        attemptEnded = true;
        this.closeActiveSub(false);
        if (err !== null) {
          this.setSnapshot({ error: err });
          this.notifyLeases((lease) => lease.onError?.(err));
          if (this.disposed || gen !== this.connectionGen) return;
        }

        let defaultTerminal = forceTerminal;
        if (!defaultTerminal && err !== null) {
          if (err.kind === "framework" && err.code === "Unavailable") {
            defaultTerminal = false;
          } else if (err.kind === "transport" && err.reconnectable) {
            defaultTerminal = false;
          } else if (err.status === 401 && hasDynamicAuth && !authRetried) {
            authRetried = true;
            defaultTerminal = false;
          } else if (err.status !== undefined && err.status >= 400) {
            defaultTerminal = isDefaultTerminalStatus(err.status);
          } else if (
            err.kind === "framework" ||
            err.kind === "domain" ||
            err.kind === "middleware"
          ) {
            defaultTerminal = true;
          } else {
            defaultTerminal = err.message === "no fetch implementation available";
          }
        }

        const policy = this.reconnectPolicy() ?? true;
        let delay: number | false;
        if (policy === false) {
          delay = false;
        } else if (typeof policy === "function") {
          try {
            delay = policy(attempt++, err);
          } catch (policyErr) {
            report(policyErr);
            delay = false;
          }
        } else if (defaultTerminal) {
          attempt++;
          delay = false;
        } else {
          delay = defaultFeedBackoff(attempt++);
        }

        if (this.disposed || gen !== this.connectionGen) return;
        if (delay === false || !Number.isFinite(delay) || delay < 0) {
          this.setSnapshot({
            status: "error",
            failureCount: this.snapshot.failureCount + (err ? 1 : 0),
            ...(err ? { error: err } : {}),
          });
          return;
        }
        this.setSnapshot({
          status: "reconnecting",
          failureCount: this.snapshot.failureCount + 1,
          ...(err ? { error: err } : {}),
        });
        const timer = setTimeout(openAttempt, Math.min(Math.max(0, delay), MAX_SAFE_TIMER_MS));
        if (typeof timer === "object" && timer !== null && "unref" in timer) {
          (timer as { unref?: () => void }).unref?.();
        }
        this.retryTimer = timer;
      };

      try {
        rt.context.transport(this.path);
      } catch (cause) {
        const err = isRspcError(cause)
          ? cause
          : new RspcTransportError("failed to resolve freshness feed context", { cause });
        finishAttempt(err, true);
        return;
      }

      const handleEvent = (ev: ChangeFeedEvent) => {
        if (this.disposed || gen !== this.connectionGen || attemptEnded) return;
        attempt = 0;
        authRetried = false;
        const eventScope = ev.type === "change" ? ev.event.scope : ev.scope || undefined;
        if (!this.boundScope && eventScope) {
          const prevTentative = this.tentativeScope;
          if (prevTentative && prevTentative !== eventScope) {
            store.markFeedDisconnect(prevTentative, activeConnId);
          }
          if (prevTentative !== eventScope) {
            store.markFeedConnect(
              eventScope,
              activeConnId,
              attemptNum,
              prevTentative ? undefined : lastEventId,
              attachStartEpochGen,
            );
          }
          this.boundScope = eventScope;
          store.scopeByIdentity.set(this.identityKey, eventScope);
          this.tentativeScope = undefined;
        }
        const connId =
          this.boundScope && eventScope && eventScope !== this.boundScope
            ? undefined
            : activeConnId;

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

      const startSub = (headers: HeadersRecord | undefined) => {
        if (this.disposed || gen !== this.connectionGen || attemptEnded) return;
        const sub = rt.subscription(this.path, null, {
          ...(headers !== undefined ? { headers } : {}),
          ...(this.options?.method !== undefined ? { method: this.options.method } : {}),
          ...(lastEventId !== undefined ? { lastEventId } : {}),
          onData: (raw) => {
            if (this.disposed || gen !== this.connectionGen || attemptEnded) return;
            const ev = parseChangeFeedEvent(raw);
            if (ev) handleEvent(ev);
          },
          onError: (err) => finishAttempt(err),
          onComplete: () => finishAttempt(null),
        });
        if (this.disposed || gen !== this.connectionGen || attemptEnded) {
          sub.unsubscribe();
        } else {
          this.activeSub = sub;
        }
      };

      const rawHeaders = this.options?.headers;
      if (typeof rawHeaders === "function") {
        void Promise.resolve()
          .then(() => rawHeaders())
          .then(
            (headers) => startSub(headers),
            (cause) => {
              const err = isRspcError(cause)
                ? cause
                : new RspcTransportError("failed to resolve freshness feed headers", {
                    cause,
                    reconnectable: true,
                  });
              finishAttempt(err);
            },
          );
      } else {
        startSub(rawHeaders);
      }
    };

    openAttempt();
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
    this.closeActiveSub(true);
    this.listeners.clear();
    this.onDispose();
  }
}

const feedRegistry = new WeakMap<QueryClient, WeakMap<object, Map<string, SharedChangeFeed>>>();

/**
 * Acquire a ref-counted live change-feed handle shared per
 * `(queryClient, client root, baseKey, procedure path, public context IDs)`.
 */
export function acquireSharedChangeFeed(
  client: QueryClient,
  runtime: ClientRuntime,
  baseKey: readonly unknown[],
  path: readonly string[],
  options?: AttachChangeFeedOptions,
  deferDispose = false,
  getRuntime?: () => ClientRuntime,
  getReconnect?: () => AttachChangeFeedOptions["reconnect"],
): ChangeFeedHandle {
  if (!runtime.hasSubscriptions) {
    throw new TypeError(
      'Live change feeds require a subscription-capable transport. Configure `subscriptions: subscriptions()` from "@rspc/client/sse" on httpTransport(), or use tauriTransport().',
    );
  }
  const boundIds = runtime.context.select(path).ids;
  const identityKey = hashKey([baseKey, path, boundIds ?? null]);
  const key = identityKey;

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
    shared = new SharedChangeFeed(client, runtime, baseKey, path, identityKey, options, () => {
      if (mapRef.get(key) === shared) mapRef.delete(key);
    });
    byIdentity.set(key, shared);
  }
  return shared.acquire(
    {
      onEvent: options?.onEvent,
      onError: options?.onError,
      getReconnect:
        getReconnect ?? (options?.reconnect !== undefined ? () => options.reconnect : undefined),
      deferDispose,
      getRuntime: getRuntime ?? (() => runtime),
    },
    options?.signal,
  );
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
    const scope =
      feedEvent.type === "change" ? feedEvent.event.scope : feedEvent.scope || undefined;
    const revStr = feedEvent.type === "change" ? feedEvent.event.rev : feedEvent.rev;
    const parsed = parseRevision(revStr);
    const resync =
      feedEvent.type === "resync" ||
      effects.some((e) => e.kind === "resync-all" || e.kind === "resync-below");
    await store.trackReconcile({ scope, epoch: parsed?.epoch, seq: parsed?.seq, resync }, () =>
      runScopeEffects(client, store, runtime, baseKey, effects),
    );
  }
}

/**
 * Reconcile an out-of-band mutation/upload `ChangeEvent` immediately (never deferred behind
 * unrelated in-flight local writes) and wait for any already-started reconciliation of the same
 * revision to finish before resolving.
 */
export async function reconcileOutOfBandChange(
  client: QueryClient,
  runtime: ClientRuntime,
  baseKey: readonly unknown[],
  change: ChangeEvent,
): Promise<void> {
  const writes = runtime.writes.get(client);
  if (writes) writes.generation++;
  const store = getFreshnessStore(client, runtime);
  const effects = collectMutationChangeEffects(store, runtime, baseKey, change, REMOTE);
  const hasAction = effects.some((e) => e.kind !== "duplicate");
  if (!hasAction) {
    await store.waitForReconcile(change.scope, change.rev);
    return;
  }
  const parsed = parseRevision(change.rev);
  await store.trackReconcile(
    {
      scope: change.scope,
      epoch: parsed?.epoch,
      seq: parsed?.seq,
      resync: effects.some((e) => e.kind === "resync-all"),
    },
    () => runScopeEffects(client, store, runtime, baseKey, effects),
  );
}
