import { type ChangeFeedEvent, type Procedure, type RspcError } from "@rspc/client";
import { hashKey, type QueryClient } from "@tanstack/query-core";
import {
  createEffect,
  createMemo,
  createOptimistic,
  createSignal,
  repeat,
  untrack,
} from "solid-js";

import {
  type AttachChangeFeedOptions,
  type ChangeFeedHandle,
  type ChangeFeedProcedureUtils,
  type ChangeFeedSnapshot,
  type ChangeFeedState,
  IDLE_CHANGE_FEED_SNAPSHOT,
  OPTIMISTIC,
  type OptimisticHandle,
  readFeedUtils,
  report,
} from "./engine";
import {
  IDLE_STATE,
  runSubscription,
  type SubscribableUtils,
  type SubscribeOptions,
  type SubscriptionState,
  stateForHash,
  subscriptionHash,
  type TaggedSubscriptionState,
  UTILS_CLIENT,
} from "./subscription";
import type { ProcedureTypes, SubscribeArgs, SubscriptionCalls } from "./types";

export type {
  ChangeFeedProcedureUtils,
  ChangeFeedSnapshot,
  ChangeFeedState,
  ChangeFeedStatus,
} from "./engine";
export type { PendingIntent } from "./pending";
export type { SubscriptionState, SubscriptionStatus } from "./subscription";

export interface CreateChangeFeedOptions {
  /** Target TanStack `QueryClient` (for example from `useQueryClient()`). */
  queryClient: QueryClient;
  /** Set `false` to disconnect and stay `"idle"` (e.g. while signed out). Defaults to `true`. */
  enabled?: boolean | undefined;
  /** Optional automatic reconnect policy override. */
  reconnect?: AttachChangeFeedOptions["reconnect"];
  /** Optional observer invoked for every received feed event (`ready`, `change`, `resync`). */
  onEvent?: ((event: ChangeFeedEvent) => void) | undefined;
  /** Optional observer invoked on connection errors. */
  onError?: ((error: RspcError<unknown, unknown>) => void) | undefined;
}

/**
 * Subscribe to a scoped live freshness change feed (an in-router `rspc::freshness::change_feed()`
 * subscription procedure such as `utils.changes`) for the owning Solid 2 scope.
 */
export function createChangeFeed(
  procedure: ChangeFeedProcedureUtils | (() => ChangeFeedProcedureUtils),
  options: () => CreateChangeFeedOptions,
): ChangeFeedState {
  const resolved = createMemo(() => {
    const proc =
      typeof procedure === "function" &&
      !(procedure as unknown as Record<symbol, unknown>)[UTILS_CLIENT]
        ? procedure()
        : procedure;
    return readFeedUtils(proc, "createChangeFeed", UTILS_CLIENT);
  });
  const resolvedOpts = createMemo(() => options());
  const resolvedQc = createMemo(() => resolvedOpts().queryClient);
  const resolvedRoot = createMemo(() => resolved().root);
  const resolvedKey = createMemo(() => {
    const { runtime, baseKey, path } = resolved();
    const sel = runtime.context.select(path);
    return resolvedOpts().enabled === false || sel.idle
      ? null
      : hashKey([baseKey, path, sel.ids ?? null]);
  });

  // Validate synchronously at setup time so missing freshness engines fail immediately.
  untrack(resolvedRoot);

  const [snapshot, setSnapshot] = createSignal<ChangeFeedSnapshot>(IDLE_CHANGE_FEED_SNAPSHOT);
  let activeHandle: ChangeFeedHandle | undefined;

  createEffect(
    () => ({ queryClient: resolvedQc(), root: resolvedRoot(), key: resolvedKey() }),
    ({ queryClient, key }) => {
      if (key === null) {
        activeHandle = undefined;
        setSnapshot(IDLE_CHANGE_FEED_SNAPSHOT);
        return;
      }
      const { runtime, engine, baseKey, path } = untrack(resolved);
      const handle = engine.acquireChangeFeed(
        queryClient,
        runtime,
        baseKey,
        path,
        {
          onEvent: (ev) => untrack(resolvedOpts).onEvent?.(ev),
          onError: (err) => untrack(resolvedOpts).onError?.(err),
        },
        true,
        () => untrack(resolved).runtime,
        () => untrack(resolvedOpts).reconnect,
      );
      activeHandle = handle;
      setSnapshot(handle.getSnapshot());
      const stop = handle.subscribe(() => setSnapshot(handle.getSnapshot()));
      return () => {
        stop();
        if (activeHandle === handle) activeHandle = undefined;
        handle.unsubscribe();
      };
    },
  );

  return {
    get status() {
      return snapshot().status;
    },
    get scope() {
      return snapshot().scope;
    },
    get error() {
      return snapshot().error;
    },
    get failureCount() {
      return snapshot().failureCount;
    },
    get resyncCount() {
      return snapshot().resyncCount;
    },
    reconnect: () => activeHandle?.reconnect(),
  };
}

/**
 * Subscribe to a subscription procedure for the lifetime of the owning scope.
 *
 * ```tsx
 * const pings = createSubscription(utils.pings, () => ({ input: null }));
 * <p>{pings.status}: {pings.data}</p>
 * ```
 *
 * Pass a procedure accessor for a reactive client view.
 * `options` is tracked: return `skipToken` to disconnect, and the stream
 * reopens when the input or context IDs change. The stream closes when the
 * owner is disposed. Connection loss and Unavailable trigger backoff unless
 * `reconnect: false`. Normal completion and other failures are terminal by default.
 * The result's fields are reactive getters, so don't destructure them.
 */
export function createSubscription<P extends Procedure>(
  procedure: SubscriptionCalls<P> | (() => SubscriptionCalls<P>),
  options: () => SubscribeArgs<P>[0],
): SubscriptionState<ProcedureTypes<P>["output"], ProcedureTypes<P>["error"]> {
  // Utils are callable proxies too. Only an accessor lacks the client symbol.
  const proc = createMemo(
    () =>
      (typeof procedure === "function" && !(procedure as unknown as SubscribableUtils)[UTILS_CLIENT]
        ? procedure()
        : procedure) as unknown as SubscribableUtils,
  );
  const root = createMemo(() => proc()[UTILS_CLIENT]);
  const [stored, setStored] = createSignal<TaggedSubscriptionState>({
    hash: null,
    client: undefined,
    state: IDLE_STATE,
  });

  // Memos compute on creation, so the first render (and SSR, where effects
  // don't run) already knows whether the stream is skipped.
  const opts = createMemo(() => options() as SubscribeOptions | symbol | undefined);
  // Equal hashes don't notify, so new options objects with the same identity
  // don't resubscribe.
  const hash = createMemo(() => subscriptionHash(proc(), opts() as SubscribeOptions | undefined));
  // Read per event so callbacks see the latest options without resubscribing.
  // `undefined` and `skipToken` read as `{}`, so no stale input carries over.
  const latest = (): SubscribeOptions => {
    const current = untrack(opts);
    return typeof current === "object" ? current : {};
  };

  // The compute half tracks the hash; the apply half opens the stream and
  // returns its cleanup, which runs before the next stream or on dispose.
  createEffect(
    () => ({ hash: hash(), client: root() }),
    ({ hash: current, client }) => {
      if (current === null) {
        setStored({ hash: null, client, state: IDLE_STATE });
        return;
      }
      // Once the options move to another stream, this one's events get no callbacks.
      return runSubscription(
        { subscribe: (subOpts) => untrack(proc).subscribe(subOpts) },
        () =>
          untrack(hash) === current && untrack(root) === client ? latest() : { reconnect: false },
        (state) => setStored({ hash: current, client, state }),
      );
    },
  );

  // Until the effect opens the stream, report `connecting` rather than `idle`.
  const state = () => stateForHash(stored(), hash(), root());

  return {
    get status() {
      return state().status;
    },
    get data() {
      return state().data;
    },
    get error() {
      return state().error;
    },
  } as SubscriptionState<ProcedureTypes<P>["output"], ProcedureTypes<P>["error"]>;
}

type ReadOptions = { select?: unknown; queries?: readonly ReadOptions[]; combine?: unknown };
type ReadResult = { data?: unknown };
type ReadHook = (options: () => any, queryClient?: () => QueryClient) => any;

/**
 * `next` with every row and object of `previous` that still has the same content.
 *
 * `<For>` renders by reference. Rows of a Solid Query result are store proxies and rows of the cache
 * are plain objects, so without this the first optimistic write would render every row anew.
 */
function reuse(previous: unknown, next: unknown): unknown {
  if (Object.is(previous, next) || !previous || !next) return next;
  if (typeof previous !== "object" || typeof next !== "object") return next;
  const rows = Array.isArray(next);
  if (rows !== Array.isArray(previous)) return next;
  if (rows) {
    const old = previous as unknown[];
    const byId = new Map(old.map((row) => [(row as { id?: unknown } | null)?.id, row]));
    const result = next.map((row, i) => {
      const id = (row as { id?: unknown } | null)?.id;
      return reuse(id === undefined ? old[i] : byId.get(id), row);
    });
    return old.length === result.length && result.every((row, i) => Object.is(row, old[i]))
      ? previous
      : result;
  }
  if (Object.getPrototypeOf(next) !== Object.prototype) return next;
  const old = previous as Record<string, unknown>;
  const keys = Object.keys(next);
  const result = Object.fromEntries(
    keys.map((key) => [key, reuse(old[key], (next as Record<string, unknown>)[key])]),
  );
  return Object.keys(old).length === keys.length &&
    keys.every((key) => key in old && Object.is(old[key], result[key]))
    ? previous
    : result;
}

/** Follow one query, and return a reader that puts optimistic data into its result. */
function followOptimistic(options: () => ReadOptions, queryClient?: () => QueryClient) {
  type Shown = { readonly handle: OptimisticHandle; readonly value: unknown } | undefined;
  const handle = createMemo(
    () => (options()?.select as { [OPTIMISTIC]?: OptimisticHandle } | undefined)?.[OPTIMISTIC],
  );
  // `@tanstack/solid-query` runs `mutate` in an `action`, which holds ordinary signals until the
  // write settles, and it holds a query's data while a refetch runs. An optimistic signal shows a
  // value in both cases. When the action settles it falls back to `held`, which is the same by then.
  const [held, setHeld] = createSignal<Shown>(undefined, { ownedWrite: true });
  const [shown, setShown] = createOptimistic<Shown>(() => held(), { ownedWrite: true });
  let lastData: unknown;
  createEffect(
    () => ({ handle: handle(), client: queryClient?.() }),
    ({ handle: current, client }) => {
      lastData = undefined;
      if (!current) return;
      let engaged = false;
      const sync = () => {
        let read: { active: boolean; value: unknown } | undefined;
        try {
          read = current.read(client);
        } catch (error) {
          report(error);
          setHeld(() => undefined);
          setShown(() => undefined);
          return;
        }
        // Until the first write this stays out of the way. From then on the cache is the source,
        // because Solid Query may still hold data that has the write in it. Once engaged, an absent
        // cache entry (eviction or clearing) must display `undefined` instead of falling back to
        // Solid Query's stale held value.
        engaged ||= !!read?.active;
        const next = engaged ? { handle: current, value: read?.value } : undefined;
        setHeld(() => next);
        setShown(() => next);
      };
      sync();
      return current.subscribe(sync);
    },
  );
  const attached = createMemo<{ readonly value: unknown } | undefined>((previous) => {
    const next = shown();
    if (!next || next.handle !== handle()) return undefined;
    const value = reuse(previous ? previous.value : lastData, next.value);
    return previous && Object.is(previous.value, value) ? previous : { value };
  });
  return (result: ReadResult): ReadResult =>
    new Proxy(result, {
      get(target, key) {
        if (key === "data") {
          const current = attached();
          if (current) return current.value;
          return (lastData = Reflect.get(target, key));
        }
        return Reflect.get(target, key);
      },
    });
}

/**
 * Wrap a hook of `@tanstack/solid-query` so that its data shows optimistic writes at once, also while
 * a mutation's `action` or a refetch holds Solid's own updates:
 *
 * ```ts
 * import * as tanstack from "@tanstack/solid-query";
 * export const useQuery = optimisticReads(tanstack.useQuery);
 * export const useInfiniteQuery = optimisticReads(tanstack.useInfiniteQuery);
 * export const useQueries = optimisticReads(tanstack.useQueries);
 * ```
 *
 * The wrapped hook has the same type and behaves the same for options that show no optimistic writes.
 */
export function optimisticReads<Hook extends ReadHook>(hook: Hook): Hook {
  return ((options: () => ReadOptions, queryClient?: () => QueryClient) => {
    if (!untrack(options)?.queries) {
      return followOptimistic(options, queryClient)(hook(options, queryClient));
    }
    const readers = repeat(
      () => options().queries!.length,
      (index) => followOptimistic(() => options().queries![index] ?? {}, queryClient),
    ) as () => ((source: ReadResult) => ReadResult)[];
    return hook(() => {
      const { combine, ...rest } = options();
      return {
        ...rest,
        combine(results: ReadResult[]) {
          const shown = results.map((result, index) => readers()[index]?.(result) ?? result);
          return typeof combine === "function" ? combine(shown) : shown;
        },
      };
    }, queryClient);
  }) as Hook;
}
