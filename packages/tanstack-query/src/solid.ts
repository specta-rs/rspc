import {
  type ChangeFeedEvent,
  extractContextIds,
  type Procedure,
  type RspcError,
} from "@rspc/client";
import { hashKey, type Mutation, type QueryClient, replaceEqualDeep } from "@tanstack/query-core";
import {
  createEffect,
  createMemo,
  createOptimistic,
  createSignal,
  isHydrating,
  snapshot as takeSnapshot,
  untrack,
} from "solid-js";

import {
  type AttachChangeFeedOptions,
  type ChangeFeedHandle,
  type ChangeFeedProcedureUtils,
  type ChangeFeedSnapshot,
  type ChangeFeedState,
  IDLE_CHANGE_FEED_SNAPSHOT,
  readFeedUtils,
} from "./engine";
import type { PendingProcedure } from "./pending";
import {
  differs,
  isReconciling,
  onReconciling,
  pendingEntries,
  type PendingEntry,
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
import type { ProcedureTypes, SubscribeArgs, SubscriptionProcedureUtils } from "./types";

export type {
  ChangeFeedProcedureUtils,
  ChangeFeedSnapshot,
  ChangeFeedState,
  ChangeFeedStatus,
} from "./engine";
export type { PendingIntent } from "./pending";
export type { PendingRule, PendingRules } from "./pending-view";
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
    return resolvedOpts().enabled === false
      ? null
      : hashKey([
          baseKey,
          path,
          extractContextIds(runtime.resolveContext(path, undefined, true)) ?? null,
        ]);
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
export function createSubscription<P extends Procedure, B = unknown>(
  procedure: SubscriptionProcedureUtils<P, B> | (() => SubscriptionProcedureUtils<P, B>),
  options: () => SubscribeArgs<P, B>[0],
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

export interface CreatePendingViewOptions {
  /** The TanStack `QueryClient` whose mutations are shown (for example from `useQueryClient()`). */
  queryClient: QueryClient;
}

/**
 * Show query data with the pending calls of some mutation procedures already applied.
 *
 * ```tsx
 * const list = useQuery(() => api.todos.list.queryOptions());
 * const todos = createPendingView(
 *   () => list.data,
 *   () => [
 *     [api.todos.create, (todos, { input, seq }) => [...todos, { id: -seq, ...input, done: false }]],
 *     [api.todos.remove, (todos, { input }) => todos.filter((todo) => todo.id !== input.id)],
 *   ],
 *   () => ({ queryClient }),
 * );
 * <For each={todos()}>{(todo) => <li>{todo.title}</li>}</For>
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
 *
 * All three arguments are tracked, so `rules` can read an accessor for a changing client view.
 * The view shows a call at once even when `mutate` runs inside an `action`.
 */
export function createPendingView<D, const P extends readonly PendingProcedure[]>(
  data: () => D,
  rules: () => PendingRules<NoInfer<Exclude<D, undefined>>, P>,
  options: CreatePendingViewOptions | (() => CreatePendingViewOptions),
): () => D {
  const client = createMemo(
    () => (typeof options === "function" ? options() : options).queryClient,
  );
  const current = createMemo(() => rules());
  const source = createMemo(() => pendingEntries(client(), current()));
  const read = (prev: readonly PendingEntry[]) => {
    const { filters, select } = source();
    return replaceEqualDeep(prev, client().getMutationCache().findAll(filters).map(select));
  };

  // A cache event inside an `action` writes a held signal. The optimistic node shows it at once,
  // and the held write becomes its base when the action settles. Mutations don't cross server
  // rendering, so a hydrating view starts empty like the server did.
  const [committed, setCommitted] = createSignal<readonly PendingEntry[]>(
    isHydrating() ? [] : untrack(() => read([])),
    { ownedWrite: true },
  );
  const [entries, setEntries] = createOptimistic(() => committed(), { ownedWrite: true });
  const sync = () => {
    const next = untrack(() => read(untrack(committed)));
    setCommitted(() => next);
    setEntries(() => next);
  };

  // The data each write ended over, copied at that moment: query data can be a store that is
  // reconciled in place. Solid evaluates a view for a held transition as well as for the screen,
  // so evaluations share nothing but this. A write is reflected in any data that differs from it.
  const endedOver = new WeakMap<object, unknown>();
  const witness = (mutation: Mutation) => {
    if (!untrack(source).filters.predicate(mutation)) return;
    let before: unknown;
    try {
      before = takeSnapshot(untrack(data));
    } catch {
      // Not loaded yet: whatever loads was read after the write.
    }
    endedOver.set(mutation, before);
  };

  // Re-reads on attach, so nothing between creation and the first effect run is lost.
  createEffect(
    () => ({ client: client(), source: source() }),
    ({ client: queryClient }) => {
      sync();
      const stopEvents = queryClient.getMutationCache().subscribe(sync);
      const stopWitness = onReconciling(queryClient, witness);
      return () => {
        stopEvents();
        stopWitness();
      };
    },
  );

  return createMemo((previous: D | undefined) => {
    const shown = data();
    return projectPending(
      shown,
      entries(),
      current(),
      // A view that did not see a write end has no optimistic frame to keep.
      (mutation) =>
        isReconciling(mutation) &&
        (!endedOver.has(mutation) || differs(endedOver.get(mutation), shown)),
      previous,
    );
  });
}
