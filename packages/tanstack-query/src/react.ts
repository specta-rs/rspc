import {
  type ChangeFeedEvent,
  type Client,
  extractContextIds,
  type Procedure,
  type Procedures,
  type RspcError,
} from "@rspc/client";
import { hashKey, type QueryClient } from "@tanstack/query-core";
import { useMutationState, useQueryClient } from "@tanstack/react-query";
import {
  createContext,
  createElement,
  type ReactElement,
  type ReactNode,
  useCallback,
  useContext,
  useEffect,
  useInsertionEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import {
  type AttachChangeFeedOptions,
  type ChangeFeedHandle,
  type ChangeFeedProcedureUtils,
  type ChangeFeedSnapshot,
  type ChangeFeedState,
  IDLE_CHANGE_FEED_SNAPSHOT,
  readFeedUtils,
} from "./engine";
import { createTanstackQueryUtils } from "./index";
import type { PendingProcedure } from "./pending";
import {
  differs,
  isReconciling,
  pendingEntries,
  type PendingRules,
  projectPending,
} from "./pending-view";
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
import type {
  CreateTanstackQueryUtilsOptions,
  ProcedureTypes,
  SubscribeArgs,
  SubscriptionProcedureUtils,
  TanstackQueryUtils,
} from "./types";

export type {
  ChangeFeedProcedureUtils,
  ChangeFeedSnapshot,
  ChangeFeedState,
  ChangeFeedStatus,
} from "./engine";
export type { PendingIntent } from "./pending";
export type { PendingRule, PendingRules } from "./pending-view";
export type { SubscriptionState, SubscriptionStatus } from "./subscription";

export interface UseChangeFeedOptions {
  /** Set `false` to disconnect and stay `"idle"` (e.g. while signed out). Defaults to `true`. */
  enabled?: boolean | undefined;
  /** Optional explicit `QueryClient` (defaults to `useQueryClient()` from `@tanstack/react-query`). */
  queryClient?: QueryClient | undefined;
  /** Optional automatic reconnect policy override. */
  reconnect?: AttachChangeFeedOptions["reconnect"];
  /** Optional observer invoked for every received feed event (`ready`, `change`, `resync`). */
  onEvent?: ((event: ChangeFeedEvent) => void) | undefined;
  /** Optional observer invoked on connection errors. */
  onError?: ((error: RspcError<unknown, unknown>) => void) | undefined;
}

export type ChangeFeedSelector<P extends Procedures, B = unknown, Sub extends boolean = true> = (
  utils: TanstackQueryUtils<P, B, Sub>,
) => ChangeFeedProcedureUtils;

export interface RspcProviderChangeFeedOptions<
  P extends Procedures,
  B = unknown,
  Sub extends boolean = true,
> extends UseChangeFeedOptions {
  /** Select the router's `change_feed()` subscription procedure (for example `(api) => api.changes`). */
  procedure: ChangeFeedSelector<P, B, Sub>;
}

export interface RspcProviderProps<
  P extends Procedures,
  B = unknown,
  Sub extends boolean = true,
> extends CreateTanstackQueryUtilsOptions {
  /** The `@rspc/client` instance scoped to this React subtree. */
  client: Client<P, B, Sub>;
  /**
   * Automatically attach a live freshness change feed for this subtree.
   * Requires `freshness={freshness()}` and a subscription-capable transport (`subscriptions()` or `tauriTransport()`).
   * Pass a selector `(api) => api.changes` or `{ procedure: (api) => api.changes, enabled, queryClient, reconnect, onEvent, onError }`.
   */
  changeFeed?:
    | ChangeFeedSelector<P, B, Sub>
    | RspcProviderChangeFeedOptions<P, B, Sub>
    | false
    | undefined;
  children: ReactNode;
}

export interface RspcContext<P extends Procedures, B = unknown, Sub extends boolean = true> {
  /** React provider supplying `client` and its memoized TanStack Query utils to descendants. */
  RspcProvider: (props: RspcProviderProps<P, B, Sub>) => ReactElement;
  /** Read the memoized `TanstackQueryUtils<P, B, Sub>` from the nearest `<RspcProvider>`. */
  useRspc: () => TanstackQueryUtils<P, B, Sub>;
  /** Read the underlying `@rspc/client` `Client<P, B, Sub>` from the nearest `<RspcProvider>`. */
  useRspcClient: () => Client<P, B, Sub>;
}

interface InternalRspcContextValue<P extends Procedures, B = unknown, Sub extends boolean = true> {
  client: Client<P, B, Sub>;
  utils: TanstackQueryUtils<P, B, Sub>;
}

const getIdleSnapshot = () => IDLE_CHANGE_FEED_SNAPSHOT;
const subscribeIdle = () => () => {};

/**
 * Subscribe to a scoped live freshness change feed (an in-router `rspc::freshness::change_feed()`
 * subscription procedure such as `utils.changes`) for the lifetime of a React component.
 */
export function useChangeFeed(
  procedure: ChangeFeedProcedureUtils,
  options?: UseChangeFeedOptions,
): ChangeFeedState {
  const queryClient = useQueryClient(options?.queryClient);
  const enabled = options?.enabled ?? true;
  const { root, runtime, baseKey, engine, path } = readFeedUtils(
    procedure,
    "useChangeFeed",
    UTILS_CLIENT,
  );
  const contextIds = extractContextIds(runtime.resolveContext(path, undefined, true));
  const identity = enabled ? hashKey([baseKey, path, contextIds ?? null]) : null;

  const callbacksRef = useRef({
    onEvent: options?.onEvent,
    onError: options?.onError,
    reconnect: options?.reconnect,
  });
  const latestRuntimeRef = useRef({ runtime, baseKey, engine, path });
  useInsertionEffect(() => {
    callbacksRef.current = {
      onEvent: options?.onEvent,
      onError: options?.onError,
      reconnect: options?.reconnect,
    };
    latestRuntimeRef.current = { runtime, baseKey, engine, path };
  });

  const handleRef = useRef<ChangeFeedHandle | null>(null);
  const storeListeners = useRef(new Set<() => void>());

  useEffect(() => {
    if (!root || identity === null) {
      handleRef.current = null;
      for (const listener of storeListeners.current) listener();
      return;
    }
    const cur = latestRuntimeRef.current;
    const handle = cur.engine.acquireChangeFeed(
      queryClient,
      cur.runtime,
      cur.baseKey,
      cur.path,
      {
        onEvent: (ev) => callbacksRef.current.onEvent?.(ev),
        onError: (err) => callbacksRef.current.onError?.(err),
      },
      true,
      () => latestRuntimeRef.current.runtime,
      () => callbacksRef.current.reconnect,
    );
    handleRef.current = handle;
    const stop = handle.subscribe(() => {
      for (const listener of storeListeners.current) listener();
    });
    for (const listener of storeListeners.current) listener();
    return () => {
      stop();
      if (handleRef.current === handle) handleRef.current = null;
      handle.unsubscribe();
    };
  }, [queryClient, root, identity]);

  const subscribe = useCallback((listener: () => void) => {
    storeListeners.current.add(listener);
    return () => {
      storeListeners.current.delete(listener);
    };
  }, []);

  const getSnapshot = useCallback((): ChangeFeedSnapshot => {
    if (identity === null) return IDLE_CHANGE_FEED_SNAPSHOT;
    return handleRef.current?.getSnapshot() ?? IDLE_CHANGE_FEED_SNAPSHOT;
  }, [identity]);

  const snapshot = useSyncExternalStore(
    identity === null ? subscribeIdle : subscribe,
    getSnapshot,
    getIdleSnapshot,
  );

  const reconnect = useCallback(() => {
    handleRef.current?.reconnect();
  }, []);

  return useMemo<ChangeFeedState>(
    () => ({
      ...snapshot,
      reconnect,
    }),
    [snapshot, reconnect],
  );
}

function RspcChangeFeedMount({
  procedure,
  options,
}: {
  procedure: ChangeFeedProcedureUtils;
  options: UseChangeFeedOptions | undefined;
}): null {
  useChangeFeed(procedure, options);
  return null;
}

/**
 * Create an SSR-safe React context (`RspcProvider`, `useRspc`, `useRspcClient`)
 * bound to your router's generated `Procedures` type.
 *
 * Each call creates an isolated React context with no module-level mutable state,
 * so concurrent SSR renders and multiple rspc routers can coexist safely.
 */
export function createRspcContext<
  P extends Procedures,
  B = unknown,
  Sub extends boolean = true,
>(): RspcContext<P, B, Sub> {
  const Context = createContext<InternalRspcContextValue<P, B, Sub> | null>(null);
  Context.displayName = "RspcContext";

  function RspcProvider({
    client,
    baseKey,
    freshness,
    changeFeed,
    children,
  }: RspcProviderProps<P, B, Sub>): ReactElement {
    const baseKeyHash = baseKey !== undefined ? hashKey(baseKey) : undefined;
    const freshnessKey = freshness && typeof freshness === "object" ? freshness.key : freshness;
    const value = useMemo<InternalRspcContextValue<P, B, Sub>>(
      () => ({
        client,
        // oxlint-disable-next-line react/memo-dependencies -- baseKey and freshness are compared by stable value key
        utils: createTanstackQueryUtils(client, { baseKey, freshness }),
      }),
      // oxlint-disable-next-line react-hooks/exhaustive-deps -- baseKey and freshness are compared by stable value key
      [client, baseKeyHash, freshnessKey],
    );

    const feedSelector =
      typeof changeFeed === "function"
        ? changeFeed
        : typeof changeFeed === "object" && changeFeed !== null
          ? changeFeed.procedure
          : undefined;
    const feedOptions =
      typeof changeFeed === "object" && changeFeed !== null ? changeFeed : undefined;

    return createElement(
      Context.Provider,
      { value },
      feedSelector
        ? createElement(RspcChangeFeedMount, {
            procedure: feedSelector(value.utils),
            options: feedOptions,
          })
        : null,
      children,
    );
  }
  RspcProvider.displayName = "RspcProvider";

  function useRspc(): TanstackQueryUtils<P, B, Sub> {
    const ctx = useContext(Context);
    if (ctx === null) {
      throw new Error(
        "useRspc must be used within an <RspcProvider> created by createRspcContext()",
      );
    }
    return ctx.utils;
  }

  function useRspcClient(): Client<P, B, Sub> {
    const ctx = useContext(Context);
    if (ctx === null) {
      throw new Error(
        "useRspcClient must be used within an <RspcProvider> created by createRspcContext()",
      );
    }
    return ctx.client;
  }

  return {
    RspcProvider,
    useRspc,
    useRspcClient,
  };
}

/**
 * Subscribe to a subscription procedure for the lifetime of a component.
 *
 * ```tsx
 * const pings = useSubscription(utils.pings, { input: null, onData: console.log });
 * pings.status; // "connecting" | "active" | "complete" | "error"
 * pings.data; // latest value
 * ```
 *
 * Pass `skipToken` to stay disconnected. The hook resubscribes when the input,
 * the context IDs or the root client changes and closes the stream on unmount.
 * Connection loss and Unavailable trigger backoff unless `reconnect: false`.
 * Normal completion and other failures are terminal by default.
 * Callbacks always see the latest render without resubscribing.
 */
export function useSubscription<P extends Procedure, B = unknown>(
  procedure: SubscriptionProcedureUtils<P, B>,
  ...args: SubscribeArgs<P, B>
): SubscriptionState<ProcedureTypes<P>["output"], ProcedureTypes<P>["error"]> {
  const opts = args[0] as SubscribeOptions | symbol | undefined;
  const proc = procedure as unknown as SubscribableUtils;
  const hash = subscriptionHash(proc, opts as SubscribeOptions | undefined);
  // Views of the same root can replace a provider without reopening a live stream.
  const client = proc[UTILS_CLIENT];

  // The utils proxy is a new object on every access, so read it through a ref.
  // Update it on commit so a discarded concurrent render can't leave its callbacks behind.
  // Insertion effects run before the effect below, so a new stream sees this render's options.
  const latest = useRef({ proc, opts, hash, client });
  useInsertionEffect(() => {
    latest.current = { proc, opts, hash, client };
  });

  const [stored, setStored] = useState<TaggedSubscriptionState>({
    hash: null,
    client,
    state: IDLE_STATE,
  });

  // `hash` and `client` identify the stream; everything else is read through `latest`.
  useEffect(() => {
    if (hash === null) {
      // oxlint-disable-next-line react/set-state-in-effect -- clear cached stream state on skipToken so resuming the same hash starts fresh
      setStored({ hash: null, client, state: IDLE_STATE });
      return;
    }
    return runSubscription(
      { subscribe: (options) => latest.current.proc.subscribe(options) },
      () => {
        // A commit for a new input lands before this effect's cleanup closes the old
        // stream. Don't hand the old stream's events to the new render's callbacks.
        const current = latest.current;
        if (current.hash !== hash || current.client !== client) return { reconnect: false };
        return (current.opts ?? {}) as SubscribeOptions;
      },
      (state) => setStored({ hash, client, state }),
    );
  }, [hash, client]);

  // Until the effect runs for a new stream, `stored` still holds the old stream's state.
  return stateForHash(stored, hash, client) as SubscriptionState<
    ProcedureTypes<P>["output"],
    ProcedureTypes<P>["error"]
  >;
}

export interface UsePendingViewOptions {
  /** Optional explicit `QueryClient` (defaults to `useQueryClient()` from `@tanstack/react-query`). */
  queryClient?: QueryClient | undefined;
}

/**
 * Show query data with the pending calls of some mutation procedures already applied.
 *
 * ```tsx
 * const list = useQuery(api.todos.list.queryOptions());
 * const todos = usePendingView(list.data, [
 *   [api.todos.create, (todos, { input, seq }) => [...todos, { id: -seq, ...input, done: false }]],
 *   [api.todos.remove, (todos, { input }) => todos.filter((todo) => todo.id !== input.id)],
 * ]);
 * ```
 *
 * Each rule pairs a mutation procedure with a reducer. Pending calls apply in the order they were
 * submitted, across all rules. `data` can be anything rendered from a query: a detail, a list, an
 * `InfiniteData` or the result of `select`. While it is `undefined` the view is too.
 *
 * A call stops being applied as soon as `data` reflects it, which can be well before its mutation
 * settles, and is rolled back if the mutation fails. Reducers therefore need not be idempotent.
 * Nothing is written to the query cache. Calls made through another `withContext` identity or
 * with a per-call `context` are not shown.
 */
export function usePendingView<D, const P extends readonly PendingProcedure[]>(
  data: D,
  rules: PendingRules<NoInfer<Exclude<D, undefined>>, P>,
  options?: UsePendingViewOptions,
): D {
  const queryClient = useQueryClient(options?.queryClient);
  const identity = hashKey(rules.map((rule) => rule[0].mutationKey()));
  const source = useMemo(
    // oxlint-disable-next-line react/memo-dependencies -- procedures are compared by mutation key
    () => pendingEntries(queryClient, rules),
    // oxlint-disable-next-line react-hooks/exhaustive-deps -- procedures are compared by mutation key
    [queryClient, identity],
  );
  const entries = useMutationState(source, queryClient);

  // The first different `data` rendered after a write is over already contains it. `memory` is
  // the previous committed render: its data, its view and whether each call it saw was reflected.
  // It is written on commit only, so a discarded or repeated render derives the same view from it.
  const memory = useRef<{ data: unknown; view: unknown; reflected: Map<unknown, boolean> }>(
    undefined,
  );
  /* oxlint-disable react/refs -- read-only during render; see above */
  const previous = memory.current;
  let changed: boolean | undefined;
  const reflected = new Map<unknown, boolean>();
  for (const { mutation } of entries) {
    reflected.set(
      mutation,
      isReconciling(mutation) &&
        // A view that first meets a write in this phase has no optimistic frame to keep.
        (previous?.reflected.get(mutation) !== false || (changed ??= differs(previous.data, data))),
    );
  }
  const view = projectPending(data, entries, rules, (m) => reflected.get(m)!, previous?.view);
  /* oxlint-enable react/refs */
  useInsertionEffect(() => {
    memory.current = { data, view, reflected };
  });
  return view;
}
