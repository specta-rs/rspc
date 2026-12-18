import {
  type CallOptions,
  type ChangeFeedEvent,
  type ChangeFeedOptions,
  type ClientRuntime,
  extractContextIds,
  type Invalidation,
  isRspcError,
  type RefreshRequest,
  type RspcError,
  type SingleFlightOptions,
  type Unsubscribable,
} from "@rspc/client";
import { hashKey, type Query, type QueryClient, type QueryFilters } from "@tanstack/query-core";

export const DEFAULT_BASE_KEY: readonly unknown[] = ["rspc"];

/** View-scoped `ClientRuntime` (preserves `withContext` bindings for change feeds). */
export const UTILS_RUNTIME: unique symbol = Symbol.for("@rspc/tanstack-query/runtime");
/** Base key prefix configured on this utils proxy. */
export const UTILS_BASE_KEY: unique symbol = Symbol.for("@rspc/tanstack-query/baseKey");
/** Installed freshness engine (if configured via `freshness()`). */
export const UTILS_ENGINE: unique symbol = Symbol.for("@rspc/tanstack-query/engine");
/** Brand symbol identifying a `FreshnessEngine` created by `freshness()`. */
export const ENGINE_BRAND: unique symbol = Symbol.for("@rspc/tanstack-query/freshnessEngine");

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

export const IDLE_CHANGE_FEED_SNAPSHOT: ChangeFeedSnapshot = Object.freeze({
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
}

export function readFeedUtils(
  utils: unknown,
  caller: string,
  clientSym: symbol,
): UtilsFeedInternals {
  const raw = utils as Record<symbol, unknown>;
  const runtime = raw[UTILS_RUNTIME] as ClientRuntime | undefined;
  if (!runtime) {
    throw new TypeError(`${caller} expects a utils proxy created by createTanstackQueryUtils()`);
  }
  const engine = raw[UTILS_ENGINE] as FreshnessEngine | undefined;
  if (!engine) {
    throw new TypeError(
      `${caller} requires a freshness engine. Pass \`freshness: freshness()\` from "@rspc/tanstack-query/freshness" to createTanstackQueryUtils().`,
    );
  }
  return {
    root: (raw[clientSym] as object | undefined) ?? runtime.root,
    runtime,
    baseKey: (raw[UTILS_BASE_KEY] as readonly unknown[] | undefined) ?? DEFAULT_BASE_KEY,
    engine,
  };
}

export interface AttachChangeFeedOptions extends Omit<
  ChangeFeedOptions,
  "url" | "after" | "onEvent" | "onState"
> {
  /** Optional explicit base URL overriding the transport's URL. */
  url?: string | undefined;
  /** Optional observer callback invoked for every received feed event (`ready`, `change`, `resync`). */
  onEvent?: ((event: ChangeFeedEvent) => void) | undefined;
}

export interface QueryOwner {
  runtime: ClientRuntime;
  queryHash: string;
  context: CallOptions["context"];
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
  path: readonly string[];
  input: unknown;
  call?: CallOptions | undefined;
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
  executeMutation(params: ExecuteMutationParams): Promise<unknown>;
  acquireChangeFeed(
    queryClient: QueryClient,
    runtime: ClientRuntime,
    baseKey: readonly unknown[],
    options?: AttachChangeFeedOptions,
    deferDispose?: boolean,
    getRuntime?: () => ClientRuntime,
  ): ChangeFeedHandle;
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

type Ids = Record<string, string | null>;

export function hintPredicate(
  baseKey: readonly unknown[],
  ids: Ids | undefined,
  hints: readonly Invalidation[],
): (query: Query) => boolean {
  const targets = new Map<string, Set<string> | "all">();
  for (const hint of hints) {
    const path = hashKey([...baseKey, ...hint.path]);
    const inputs = targets.get(path) ?? new Set<string>();
    if (inputs === "all") continue;
    targets.set(path, Object.hasOwn(hint, "input") ? inputs.add(hashKey([hint.input])) : "all");
  }
  return ({ queryKey }) => {
    const meta = queryKey.at(-1) as
      | { type?: string; skipped?: boolean; input?: unknown; context?: Ids }
      | undefined;
    if (!meta || meta.skipped || (meta.type !== "query" && meta.type !== "infinite")) return false;
    const inputs = targets.get(hashKey(queryKey.slice(0, -1)));
    if (!inputs) return false;
    if (
      meta.context &&
      !Object.entries(meta.context).every(
        ([key, id]) => ids && Object.hasOwn(ids, key) && ids[key] === id,
      )
    )
      return false;
    return inputs === "all" || (meta.type === "query" && inputs.has(hashKey([meta.input ?? null])));
  };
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
): Promise<void> {
  const filters: QueryFilters = {
    predicate: (q) => !applied.has(q) && predicate(q),
  };
  const cache = client.getQueryCache();
  const pending: Promise<unknown>[] = [];
  for (const query of cache.findAll(filters)) {
    if ((query.queryKey.at(-1) as { type?: string } | undefined)?.type === "infinite") {
      trackInfiniteStale(client, query);
    }
    if (query.state.fetchStatus !== "fetching") continue;
    const prevPromise = query.promise;
    if (query.getObserversCount() && (query.isDisabled() || query.isStatic())) {
      void query.cancel({ revert: true });
      if (prevPromise && query.state.fetchStatus === "fetching") {
        pending.push(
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
      pending.push(
        prevPromise
          .catch(() => undefined)
          .then(() => {
            if (cache.get(query.queryHash) !== query) return;
            query.invalidate();
            if (query.getObserversCount() && (query.isDisabled() || query.isStatic())) return;
            if (query.state.fetchStatus !== "idle") {
              return query.promise?.catch(() => undefined);
            }
            const next = query.fetch().catch(() => undefined);
            return isPaused(query) ? undefined : next;
          }),
      );
      continue;
    }
    const refreshed = query.fetch().catch(() => undefined);
    if (!isPaused(query)) pending.push(refreshed);
  }
  await Promise.all([...pending, client.invalidateQueries(filters)]);
}

function namespaceQueryPredicate(baseKey: readonly unknown[]): (query: Query) => boolean {
  const prefix = hashKey(baseKey);
  return ({ queryKey }) => {
    if (queryKey.length <= baseKey.length + 1) return false;
    if (hashKey(queryKey.slice(0, baseKey.length)) !== prefix) return false;
    const meta = queryKey.at(-1) as { type?: string; skipped?: boolean } | undefined;
    return !!meta && !meta.skipped && (meta.type === "query" || meta.type === "infinite");
  };
}

async function conservativeNamespaceReconcile(
  client: QueryClient,
  baseKey: readonly unknown[],
  hasEvict: boolean,
): Promise<void> {
  const predicate = namespaceQueryPredicate(baseKey);
  if (hasEvict) {
    const matched = client.getQueryCache().findAll({ predicate });
    const toRemove: Query[] = [];
    for (const query of matched) {
      const observed = query.getObserversCount() > 0;
      void query.cancel({ silent: true });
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
    return;
  }
  await invalidateMatchedQueries(client, predicate, new Set());
}

/**
 * Plain-tier mutation executor: applies path/input invalidation hints without pulling
 * `FreshnessStore`, `freshness-machine`, or single-flight machinery into the bundle.
 *
 * If a mutation unexpectedly returns a server `change` envelope (for example under `freshness: false`
 * opt-out), falls back safely to conservative namespace invalidation/eviction without failing the write.
 */
export async function executePlainMutation(
  runtime: ClientRuntime,
  client: QueryClient,
  baseKey: readonly unknown[],
  path: readonly string[],
  input: unknown,
  call?: CallOptions,
): Promise<unknown> {
  const ids = extractContextIds(call?.context);
  let result;
  try {
    result = await runtime.mutation(path, input, call);
  } catch (err) {
    if (isRspcError(err) && err.change) {
      try {
        await conservativeNamespaceReconcile(client, baseKey, err.change.evict.length > 0);
      } catch (reconcileErr) {
        report(reconcileErr);
      }
    }
    throw err;
  }

  const { data, invalidations, change } = result;
  if (!invalidations.length && !change) return data;
  try {
    if (change) {
      await conservativeNamespaceReconcile(client, baseKey, change.evict.length > 0);
    } else {
      await invalidateMatchedQueries(client, hintPredicate(baseKey, ids, invalidations), new Set());
    }
  } catch (reconcileErr) {
    report(reconcileErr);
  }
  return data;
}
