import {
  type CallOptions,
  type ChangeFeedEvent,
  type ChangeFeedWireEvent,
  type ClientRuntime,
  type ContextIds,
  type ContextTarget,
  type HeadersInput,
  type MutationAttempt,
  type MutationCallOptions,
  type RefreshRequest,
  type RspcError,
  type SingleFlightOptions,
  type Unsubscribable,
} from "@rspc/client";
import {
  hashKey,
  type MutationFunctionContext,
  type Query,
  type QueryClient,
  type QueryFilters,
} from "@tanstack/query-core";

import type { OptimisticUpdate, OptimisticWrite } from "./types";

export const DEFAULT_BASE_KEY: readonly unknown[] = ["rspc"];

/** View-scoped `ClientRuntime` (preserves `withContext` bindings for change feeds). */
export const UTILS_RUNTIME: unique symbol = Symbol.for("@rspc/tanstack-query/runtime");
/** Base key prefix configured on this utils proxy. */
export const UTILS_BASE_KEY: unique symbol = Symbol.for("@rspc/tanstack-query/baseKey");
/** Installed freshness engine (if configured via `freshness()`). */
export const UTILS_ENGINE: unique symbol = Symbol.for("@rspc/tanstack-query/engine");
/** Procedure path segments of a utils proxy node (empty on the root utils proxy). */
export const UTILS_PATH: unique symbol = Symbol.for("@rspc/tanstack-query/path");
/** Brand symbol identifying a `FreshnessEngine` created by `freshness()`. */
export const ENGINE_BRAND: unique symbol = Symbol.for("@rspc/tanstack-query/freshnessEngine");

/**
 * A resumable `change_feed()` subscription procedure from `createTanstackQueryUtils()`
 * whose transport supports subscriptions. Bind any required context via `withContext(...)`.
 */
export interface ChangeFeedProcedureUtils {
  readonly "~types": {
    readonly input: null;
    readonly output: ChangeFeedWireEvent;
    readonly error: unknown;
  };
  subscribe(opts?: { lastEventId?: string | undefined }): Unsubscribable;
}

export type ChangeFeedStatus =
  | "idle"
  | "connecting"
  | "live"
  | "resyncing"
  | "reconnecting"
  | "error";

export interface ChangeFeedSnapshot {
  readonly status: ChangeFeedStatus;
  /** Server-reported scope string once connected (diagnostic only). */
  readonly scope: string | undefined;
  /** Most recent transport/connection error while reconnecting or stopped, or `null`. */
  readonly error: RspcError<unknown, unknown> | null;
  /** Consecutive failed attempts since the last live handshake. */
  readonly failureCount: number;
  /** Number of `resync` events applied on this feed handle. */
  readonly resyncCount: number;
}

export interface ChangeFeedState extends ChangeFeedSnapshot {
  /** Abort any active attempt or backoff timer and reconnect immediately. */
  readonly reconnect: () => void;
}

export interface ChangeFeedHandle extends Unsubscribable {
  getSnapshot(): ChangeFeedSnapshot;
  subscribe(listener: () => void): () => void;
  reconnect(): void;
}

export const IDLE_CHANGE_FEED_SNAPSHOT: ChangeFeedSnapshot = /* @__PURE__ */ Object.freeze({
  status: "idle",
  scope: undefined,
  error: null,
  failureCount: 0,
  resyncCount: 0,
});

export interface UtilsFeedInternals {
  readonly root: object;
  readonly runtime: ClientRuntime;
  readonly baseKey: readonly unknown[];
  readonly engine: FreshnessEngine;
  readonly path: readonly string[];
}

export function readFeedUtils(
  procedure: unknown,
  caller: string,
  clientSym: symbol,
): UtilsFeedInternals {
  const raw = procedure as Record<symbol, unknown> | null | undefined;
  const runtime = raw?.[UTILS_RUNTIME] as ClientRuntime | undefined;
  if (!runtime) {
    throw new TypeError(
      `${caller} expects a change_feed() subscription procedure from createTanstackQueryUtils() (for example \`utils.changes\`).`,
    );
  }
  const path = raw?.[UTILS_PATH] as readonly string[] | undefined;
  if (!path || path.length === 0) {
    throw new TypeError(
      `${caller} expects a change_feed() subscription procedure (for example \`utils.changes\`), not the root utils proxy.`,
    );
  }
  const engine = raw?.[UTILS_ENGINE] as FreshnessEngine | undefined;
  if (!engine) {
    throw new TypeError(
      `${caller} requires a freshness engine. Pass \`freshness: freshness()\` from "@rspc/tanstack-query/freshness" to createTanstackQueryUtils().`,
    );
  }
  return {
    root: (raw?.[clientSym] as object | undefined) ?? runtime.root,
    runtime,
    baseKey: (raw?.[UTILS_BASE_KEY] as readonly unknown[] | undefined) ?? DEFAULT_BASE_KEY,
    engine,
    path,
  };
}

export interface AttachChangeFeedOptions {
  /** Optional static or dynamic headers merged on every connect/reconnect attempt. */
  headers?: HeadersInput | undefined;
  /** Override the HTTP method (`"GET"` or `"POST"`) for the change-feed subscription. */
  method?: "GET" | "POST" | undefined;
  /** Abort signal to close this feed handle. */
  signal?: AbortSignal | undefined;
  /**
   * Automatic reconnect policy (default `true` with jittered exponential backoff; retries once on
   * 401 when dynamic headers or context providers are configured before stopping on other 4xx
   * responses besides 408/429). Passing a custom function overrides the default retry rule.
   */
  reconnect?:
    | boolean
    | ((attempt: number, error?: RspcError<unknown, unknown> | null) => number | false)
    | undefined;
  /** Optional observer callback invoked for every received feed event (`ready`, `change`, `resync`). */
  onEvent?: ((event: ChangeFeedEvent) => void) | undefined;
  /** Optional observer callback invoked on transport, protocol, or server errors. */
  onError?: ((error: RspcError<unknown, unknown>) => void) | undefined;
}

export interface QueryOwner {
  runtime: ClientRuntime;
  queryHash: string;
  contextIds: ContextIds | undefined;
  request: RefreshRequest;
  infinite?: boolean | undefined;
  initialPageParam?: unknown;
  inputFor?: ((param: unknown) => unknown) | undefined;
  getNextPageParam?:
    | ((
        lastPage: unknown,
        allPages: unknown[],
        lastPageParam: unknown,
        allPageParams: unknown[],
      ) => unknown)
    | undefined;
}

export interface ExecuteQueryParams {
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

export interface ExecuteMutationParams {
  runtime: ClientRuntime;
  client: QueryClient;
  baseKey: readonly unknown[];
  mode: SingleFlightOptions | "invalidate" | "nonInvalidating";
  /** Whose context keys the write declares. */
  target: ContextTarget;
  /** Send the write once, with the refresh offers of the engine if it has any. */
  send: (offers?: MutationCallOptions) => Promise<MutationAttempt>;
  /** Called once the write attempt is over, before any read is reconciled with it. */
  onAttempt?: ((attempt: MutationAttempt) => void) | undefined;
  /** Called for each query that the reply itself brought up to date. */
  onRefreshed?: ((query: Query) => void) | undefined;
}

/**
 * Injected causal freshness & single-flight engine created by `freshness()` from
 * `@rspc/tanstack-query/freshness`.
 */
export interface FreshnessEngine {
  readonly [ENGINE_BRAND]: true;
  /** Stable value hash so inline `freshness()` calls in React JSX keep memo identity. */
  readonly key: string;
  readonly singleFlight: boolean | SingleFlightOptions | undefined;
  executeQuery(params: ExecuteQueryParams): Promise<unknown>;
  markQuery(fn: object, owner: QueryOwner): void;
  executeMutation(params: ExecuteMutationParams): Promise<MutationAttempt>;
  /** Certified scope and revision of the query's current data. */
  revisionOf(
    client: QueryClient,
    runtime: ClientRuntime,
  ): (query: Query) => { scope?: string | undefined; rev?: string | undefined } | undefined;
  acquireChangeFeed(
    queryClient: QueryClient,
    runtime: ClientRuntime,
    baseKey: readonly unknown[],
    path: readonly string[],
    options?: AttachChangeFeedOptions,
    deferDispose?: boolean,
    getRuntime?: () => ClientRuntime,
    getReconnect?: () => AttachChangeFeedOptions["reconnect"],
  ): ChangeFeedHandle;
}

/** Found on a `select` that shows optimistic writes, so that adapters can follow it. */
export const OPTIMISTIC: unique symbol = Symbol.for("@rspc/tanstack-query/optimistic");

export interface OptimisticHandle {
  /** Data with the writes in flight applied, then the caller's own `select`. */
  select(data: unknown, client?: QueryClient, callerOptions?: unknown): unknown;
  /** Called with every query whose shown data may have changed. */
  subscribe(listener: (query: Query) => void): () => void;
  /** What the query shows now, from the cache, and whether a write changes it. */
  read(client?: QueryClient): { active: boolean; value: unknown } | undefined;
}

/** One `queryOptions()` call. */
export interface OptimisticRead {
  readonly runtime: ClientRuntime;
  readonly queryKey: readonly unknown[];
  readonly queryFn: object;
  /** The procedure input as the application passed it. */
  readonly queryInput: unknown;
  readonly select: ((data: unknown) => unknown) | undefined;
  readonly queryKeyHashFn?: ((queryKey: readonly unknown[]) => string) | undefined;
}

/** One `mutationOptions({ optimistic })` call. */
export interface OptimisticSubmit {
  readonly runtime: ClientRuntime;
  readonly baseKey: readonly unknown[];
  readonly author: (write: OptimisticWrite<any>, update: OptimisticUpdate) => void;
  /** Certified revision of a query's current data, if there is a freshness engine. */
  readonly revisionOf:
    | ((query: Query) => { scope?: string | undefined; rev?: string | undefined } | undefined)
    | undefined;
}

/** Created by `optimistic()` from `@rspc/tanstack-query/optimistic`. */
export interface OptimisticEngine {
  /** The only `QueryClient` this engine shows writes in, if it is limited to one. */
  readonly queryClient: QueryClient | undefined;
  /** The same engine for one `QueryClient`, unless it is limited to one already. */
  pin(client: QueryClient | undefined): OptimisticEngine;
  /** Learn that a client fetches with this runtime. */
  attach(client: QueryClient, runtime: ClientRuntime): void;
  select(read: OptimisticRead): ((data: unknown) => unknown) | undefined;
  submit(params: OptimisticSubmit, variables: unknown, ctx: MutationFunctionContext): void;
  /** Start one attempt of a submitted write. Call the result when the attempt is over. */
  track(
    ctx: MutationFunctionContext,
    variables: unknown,
  ): ((attempt: MutationAttempt) => void) | undefined;
  refreshed(client: QueryClient, query: Query): void;
}

export function isFreshnessEngine(value: unknown): value is FreshnessEngine {
  return (
    typeof value === "object" &&
    value !== null &&
    (value as { [ENGINE_BRAND]?: unknown })[ENGINE_BRAND] === true
  );
}

/** Per-root mode registry preventing mixed plain + freshness-engine utils on one client root. */
const rootEngineMode = new WeakMap<object, boolean>();

export function assertConsistentRootMode(root: object, hasEngine: boolean): void {
  const prev = rootEngineMode.get(root);
  if (prev === undefined) {
    rootEngineMode.set(root, hasEngine);
  } else if (prev !== hasEngine) {
    throw new TypeError(
      "Cannot mix plain and freshness-enabled createTanstackQueryUtils() instances for the same rspc client root.",
    );
  }
}

export function report(error: unknown) {
  try {
    const host = globalThis as { reportError?: (error: unknown) => void };
    if (typeof host.reportError === "function") host.reportError(error);
    else console.error("rspc cache reconciliation failed", error);
  } catch {}
}

/** Whether two procedure path tuples are segment-for-segment equal. */
export const samePath = (a: readonly string[], b: readonly string[]) =>
  a.length === b.length && a.every((seg, i) => seg === b[i]);

/** Cancel, clear, and either remove (unobserved) or refetch (active) each evicted query. */
export function evictQueries(
  client: QueryClient,
  queries: readonly Query[],
  onEvict?: (query: Query, observed: boolean) => void,
): void {
  if (!queries.length) return;
  const toRemove = new Set<Query>();
  for (const query of queries) {
    const observed = query.getObserversCount() > 0;
    void query.cancel({ silent: true });
    onEvict?.(query, observed);
    query.setState({
      data: undefined,
      dataUpdatedAt: 0,
      status: "pending",
      fetchStatus: "idle",
      error: null,
      isInvalidated: true,
    });
    if (!observed) toRemove.add(query);
    else if (query.isActive() && !query.isStatic()) void query.fetch().catch(() => undefined);
  }
  if (toRemove.size) client.removeQueries({ predicate: (q) => toRemove.has(q) });
}

/** Whether `entry`'s context IDs agree with `scope` on every key present in both. */
export function sharesIdentity(entry: ContextIds | undefined, scope: ContextIds): boolean {
  return (
    !entry || Object.entries(entry).every(([k, v]) => !Object.hasOwn(scope, k) || scope[k] === v)
  );
}

const staleInfinite = new WeakMap<QueryClient, WeakSet<Query>>();

export function trackInfiniteStale(client: QueryClient, query: Query) {
  let tracked = staleInfinite.get(client);
  if (!tracked) {
    const set = new WeakSet<Query>();
    tracked = set;
    staleInfinite.set(client, set);
    const cache = client.getQueryCache();
    cache.subscribe((event) => {
      if (event.type === "removed") {
        set.delete(event.query);
        return;
      }
      if (event.type !== "updated" || event.action.type !== "success" || !set.has(event.query))
        return;
      const fetchMore = (event.query.state.fetchMeta as { fetchMore?: unknown } | null)?.fetchMore;
      if (!event.action.manual && fetchMore) {
        const target = event.query;
        target.invalidate();
        queueMicrotask(() => {
          if (
            set.has(target) &&
            cache.get(target.queryHash) === target &&
            target.isActive() &&
            !target.isStatic() &&
            target.state.fetchStatus === "idle"
          ) {
            void target.fetch().catch(() => undefined);
          }
        });
      } else {
        set.delete(event.query);
      }
    });
  }
  tracked.add(query);
}

const isPaused = (query: Query) => query.state.fetchStatus === "paused";

export async function invalidateMatchedQueries(
  client: QueryClient,
  predicate: (query: Query) => boolean,
  applied: Set<Query>,
  uncertain = false,
): Promise<void> {
  const cache = client.getQueryCache();
  const targets = new Set(cache.findAll({ predicate: (q) => !applied.has(q) && predicate(q) }));
  if (!targets.size) return;
  const filters: QueryFilters = { predicate: (q) => targets.has(q) && !applied.has(q) };
  const started = new Map<Query, Promise<unknown>>();
  for (const query of targets) {
    if ((query.queryKey.at(-1) as { type?: string } | undefined)?.type === "infinite") {
      trackInfiniteStale(client, query);
    }
    if (query.state.fetchStatus !== "fetching") continue;
    const prevPromise = query.promise;
    if (query.getObserversCount() && (query.isDisabled() || query.isStatic())) {
      void query.cancel({ revert: true });
      if (prevPromise && query.state.fetchStatus === "fetching") {
        started.set(
          query,
          prevPromise.then(
            () => {
              if (cache.get(query.queryHash) === query && query.state.fetchStatus === "idle") {
                query.invalidate();
              }
              return undefined;
            },
            () => undefined,
          ),
        );
      }
      continue;
    }
    void query.cancel({ silent: true, revert: true });
    query.invalidate();
    if (cache.get(query.queryHash) !== query) continue;
    applied.add(query);
    if (prevPromise && query.state.fetchStatus === "fetching") {
      const restart = () => {
        if (cache.get(query.queryHash) !== query) return;
        query.invalidate();
        if (query.getObserversCount() && (query.isDisabled() || query.isStatic())) return;
        if (query.state.fetchStatus !== "idle") {
          return query.promise?.catch(() => undefined);
        }
        const next = query.fetch().catch(() => undefined);
        return isPaused(query) ? undefined : next;
      };
      started.set(query, prevPromise.then(restart, restart));
      continue;
    }
    const refreshed = query.fetch();
    void refreshed.catch(() => undefined);
    if (!isPaused(query)) started.set(query, query.promise ?? refreshed);
  }
  // TanStack resumes paused mutations before paused queries, and adapters such as
  // Vue Query defer `invalidateQueries` refetches via `nextTick()`. Track each
  // matched active read independently: follow replacement fetches on concurrent
  // cancel/restart, and release early only on removal, pause, or uncertain first fail.
  const waiters = new Map<Query, () => void>();
  const tracked = new Map<Query, Promise<void>>();
  const releasedQueries = new Set<Query>();
  let releaseInvalidation!: () => void;
  const invalidationInterrupted = new Promise<void>((resolve) => {
    releaseInvalidation = resolve;
  });
  const interruptInvalidation = () => {
    // Queue behind any microtask already scheduled by `invalidateQueries` (e.g. Vue's `nextTick`).
    void Promise.resolve().then(releaseInvalidation);
  };
  const track = (query: Query, initial: Promise<unknown>) => {
    if (tracked.has(query) || releasedQueries.has(query)) return;
    let released = false;
    const stopWait = new Promise<void>((resolve) => {
      waiters.set(query, () => {
        released = true;
        resolve();
      });
    });
    const follow = (async () => {
      let p: Promise<unknown> | undefined = initial;
      while (p) {
        await p.catch(() => undefined);
        if (released || cache.get(query.queryHash) !== query || isPaused(query)) return;
        let next = query.promise;
        if (!next) {
          await Promise.resolve();
          if (released || cache.get(query.queryHash) !== query || isPaused(query)) return;
          next = query.promise;
        }
        p = next && next !== p ? next : undefined;
      }
    })();
    tracked.set(
      query,
      Promise.race([follow, stopWait]).finally(() => {
        waiters.delete(query);
      }),
    );
  };
  for (const [query, initial] of started) track(query, initial);

  const stop = cache.subscribe((e) => {
    if (!targets.has(e.query)) return;
    if (e.type === "removed") {
      releasedQueries.add(e.query);
      waiters.get(e.query)?.();
      return;
    }
    if (e.type !== "updated") return;
    if (e.action.type === "fetch") {
      if (e.query.promise && !isPaused(e.query)) track(e.query, e.query.promise);
      return;
    }
    if (e.action.type === "pause" || (uncertain && e.action.type === "failed")) {
      releasedQueries.add(e.query);
      waiters.get(e.query)?.();
      interruptInvalidation();
    }
  });
  const trackFetching = () => {
    for (const query of targets) {
      if (query.state.fetchStatus === "fetching" && query.promise) track(query, query.promise);
    }
  };
  try {
    const invalidated = client.invalidateQueries(filters).catch(() => undefined);
    if ([...targets].some((q) => !applied.has(q) && isPaused(q))) interruptInvalidation();
    trackFetching();
    await Promise.race([invalidated, invalidationInterrupted]);
    trackFetching();
    await Promise.all(tracked.values());
  } finally {
    stop();
  }
}

export function namespaceQueryPredicate(
  baseKey: readonly unknown[],
  ids?: ContextIds,
): (query: Query) => boolean {
  const prefix = hashKey(baseKey);
  return ({ queryKey }) => {
    if (queryKey.length <= baseKey.length + 1) return false;
    if (hashKey(queryKey.slice(0, baseKey.length)) !== prefix) return false;
    const meta = queryKey.at(-1) as
      | { type?: string; skipped?: boolean; context?: ContextIds }
      | undefined;
    return (
      !!meta &&
      !meta.skipped &&
      (meta.type === "query" || meta.type === "infinite") &&
      (!ids || sharesIdentity(meta.context, ids))
    );
  };
}

async function conservativeNamespaceReconcile(
  client: QueryClient,
  baseKey: readonly unknown[],
  hasEvict: boolean,
): Promise<void> {
  const predicate = namespaceQueryPredicate(baseKey);
  if (hasEvict) {
    evictQueries(client, client.getQueryCache().findAll({ predicate }));
    return;
  }
  await invalidateMatchedQueries(client, predicate, new Set());
}

/**
 * Plain-tier mutation executor: handles mutations without pulling `FreshnessStore`,
 * `freshness-machine`, or single-flight machinery into the bundle.
 *
 * If a mutation returns a server `change` envelope (for example under `freshness: false`
 * opt-out), falls back safely to conservative namespace invalidation/eviction without failing the write.
 */
export async function executePlainMutation({
  runtime,
  client,
  baseKey,
  mode,
  target,
  send,
  onAttempt,
}: ExecuteMutationParams): Promise<MutationAttempt> {
  const ids = runtime.context.select(target).ids;
  const attempt = await send();
  onAttempt?.(attempt);
  const { change } = attempt.ok ? attempt.value : attempt;
  try {
    if (change) {
      await conservativeNamespaceReconcile(client, baseKey, change.evict.length > 0);
    } else if (!attempt.ok && mode !== "nonInvalidating" && attempt.unanswered) {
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
