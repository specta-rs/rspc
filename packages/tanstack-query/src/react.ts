import {
  type ChangeFeedEvent,
  type Client,
  type ClientRuntime,
  extractContextIds,
  type Procedure,
  type Procedures,
  type RspcError,
} from "@rspc/client";
import { hashKey, type QueryClient } from "@tanstack/query-core";
import { useQueryClient } from "@tanstack/react-query";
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
  type ChangeFeedHandle,
  type ChangeFeedSnapshot,
  type ChangeFeedState,
  DEFAULT_BASE_KEY,
  type FreshnessEngine,
  IDLE_CHANGE_FEED_SNAPSHOT,
  UTILS_BASE_KEY,
  UTILS_ENGINE,
  UTILS_RUNTIME,
} from "./engine";
import { createTanstackQueryUtils } from "./index";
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

export type { ChangeFeedSnapshot, ChangeFeedState, ChangeFeedStatus } from "./engine";
export type { SubscriptionState, SubscriptionStatus } from "./subscription";

export interface UseChangeFeedOptions {
  /** Set `false` to disconnect and stay `"idle"` (e.g. while signed out). Defaults to `true`. */
  enabled?: boolean | undefined;
  /** Optional explicit `QueryClient` (defaults to `useQueryClient()` from `@tanstack/react-query`). */
  queryClient?: QueryClient | undefined;
  /** Optional observer invoked for every received feed event (`ready`, `change`, `resync`). */
  onEvent?: ((event: ChangeFeedEvent) => void) | undefined;
  /** Optional observer invoked on connection errors. */
  onError?: ((error: RspcError<unknown, unknown>) => void) | undefined;
}

export interface RspcProviderProps<
  P extends Procedures,
  B = unknown,
> extends CreateTanstackQueryUtilsOptions {
  /** The `@rspc/client` instance scoped to this React subtree. */
  client: Client<P, B>;
  /**
   * Automatically attach a live SSE freshness change feed for this subtree.
   * Requires `freshness={freshness()}` and `changeFeed: changeFeed()` on `httpTransport`.
   * Pass `true` for defaults or `{ enabled, queryClient, onEvent, onError }`.
   */
  changeFeed?: boolean | UseChangeFeedOptions | undefined;
  children: ReactNode;
}

export interface RspcContext<P extends Procedures, B = unknown> {
  /** React provider supplying `client` and its memoized TanStack Query utils to descendants. */
  RspcProvider: (props: RspcProviderProps<P, B>) => ReactElement;
  /** Read the memoized `TanstackQueryUtils<P, B>` from the nearest `<RspcProvider>`. */
  useRspc: () => TanstackQueryUtils<P, B>;
  /** Read the underlying `@rspc/client` `Client<P, B>` from the nearest `<RspcProvider>`. */
  useRspcClient: () => Client<P, B>;
}

interface InternalRspcContextValue<P extends Procedures, B = unknown> {
  client: Client<P, B>;
  utils: TanstackQueryUtils<P, B>;
}

function getIdleSnapshot(): ChangeFeedSnapshot {
  return IDLE_CHANGE_FEED_SNAPSHOT;
}

function subscribeIdle(): () => void {
  return () => {};
}

interface UtilsInternals {
  [UTILS_CLIENT]?: object;
  [UTILS_RUNTIME]?: ClientRuntime;
  [UTILS_BASE_KEY]?: readonly unknown[];
  [UTILS_ENGINE]?: FreshnessEngine;
}

function readUtilsInternals<P extends Procedures, B>(
  utils: TanstackQueryUtils<P, B>,
  callerName: string,
) {
  const raw = utils as unknown as UtilsInternals;
  const runtime = raw[UTILS_RUNTIME];
  if (!runtime) {
    throw new TypeError(
      `${callerName} expects a utils proxy created by createTanstackQueryUtils()`,
    );
  }
  const engine = raw[UTILS_ENGINE];
  if (!engine) {
    throw new TypeError(
      `${callerName} requires a freshness engine. Pass \`freshness: freshness()\` from "@rspc/tanstack-query/freshness" to createTanstackQueryUtils().`,
    );
  }
  return {
    root: raw[UTILS_CLIENT] ?? runtime.root,
    runtime,
    baseKey: raw[UTILS_BASE_KEY] ?? DEFAULT_BASE_KEY,
    engine,
  };
}

/**
 * Subscribe to the scoped live SSE freshness change feed (`GET {url}/_changes`) for the
 * lifetime of a React component.
 *
 * - Shares one ref-counted connection per `(queryClient, client root, baseKey, public context IDs)`.
 * - StrictMode-safe (deferred close prevents spurious fetches or epoch bumps).
 * - SSR-safe (`status: "idle"` with zero timers or listeners on the server).
 * - Reattaches cleanly when `utils` context IDs or `enabled` change; callback updates never reconnect.
 */
export function useChangeFeed<P extends Procedures, B = unknown>(
  utils: TanstackQueryUtils<P, B>,
  options?: UseChangeFeedOptions,
): ChangeFeedState {
  const queryClient = useQueryClient(options?.queryClient);
  const enabled = options?.enabled ?? true;
  const { root, runtime, baseKey, engine } = readUtilsInternals(utils, "useChangeFeed");
  const contextIds = extractContextIds(runtime.boundContext());
  const identity = enabled ? hashKey([baseKey, contextIds ?? null]) : null;

  const callbacksRef = useRef({ onEvent: options?.onEvent, onError: options?.onError });
  const latestRuntimeRef = useRef({ runtime, baseKey, engine });
  useInsertionEffect(() => {
    callbacksRef.current = { onEvent: options?.onEvent, onError: options?.onError };
    latestRuntimeRef.current = { runtime, baseKey, engine };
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
      {
        onEvent: (ev) => callbacksRef.current.onEvent?.(ev),
        onError: (err) => callbacksRef.current.onError?.(err),
      },
      true,
      () => latestRuntimeRef.current.runtime,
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

function RspcChangeFeedMount<P extends Procedures, B>({
  utils,
  options,
}: {
  utils: TanstackQueryUtils<P, B>;
  options: UseChangeFeedOptions | undefined;
}): null {
  useChangeFeed(utils, options);
  return null;
}

/**
 * Create an SSR-safe React context (`RspcProvider`, `useRspc`, `useRspcClient`)
 * bound to your router's generated `Procedures` type.
 *
 * Each call creates an isolated React context with no module-level mutable state,
 * so concurrent SSR renders and multiple rspc routers can coexist safely.
 */
export function createRspcContext<P extends Procedures, B = unknown>(): RspcContext<P, B> {
  const Context = createContext<InternalRspcContextValue<P, B> | null>(null);
  Context.displayName = "RspcContext";

  function RspcProvider({
    client,
    baseKey,
    freshness,
    changeFeed,
    children,
  }: RspcProviderProps<P, B>): ReactElement {
    const baseKeyHash = baseKey !== undefined ? hashKey(baseKey) : undefined;
    const freshnessKey = freshness && typeof freshness === "object" ? freshness.key : freshness;
    const value = useMemo<InternalRspcContextValue<P, B>>(
      () => ({
        client,
        // oxlint-disable-next-line react/memo-dependencies -- baseKey and freshness are compared by stable value key
        utils: createTanstackQueryUtils(client, { baseKey, freshness }),
      }),
      // oxlint-disable-next-line react-hooks/exhaustive-deps -- baseKey and freshness are compared by stable value key
      [client, baseKeyHash, freshnessKey],
    );

    const mountFeed =
      changeFeed === true || (typeof changeFeed === "object" && changeFeed !== null);
    const feedOptions =
      typeof changeFeed === "object" && changeFeed !== null ? changeFeed : undefined;

    return createElement(
      Context.Provider,
      { value },
      mountFeed
        ? createElement(RspcChangeFeedMount, {
            utils: value.utils as TanstackQueryUtils<Procedures>,
            options: feedOptions,
          })
        : null,
      children,
    );
  }
  RspcProvider.displayName = "RspcProvider";

  function useRspc(): TanstackQueryUtils<P, B> {
    const ctx = useContext(Context);
    if (ctx === null) {
      throw new Error(
        "useRspc must be used within an <RspcProvider> created by createRspcContext()",
      );
    }
    return ctx.utils;
  }

  function useRspcClient(): Client<P, B> {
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
