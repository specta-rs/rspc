import { type ClientRuntime, type MutationAttempt, parseRevision } from "@rspc/client";
import {
  environmentManager,
  hashKey,
  type Mutation,
  type MutationFunctionContext,
  notifyManager,
  type Query,
  type QueryClient,
  replaceEqualDeep,
} from "@tanstack/query-core";

import {
  OPTIMISTIC,
  type OptimisticEngine,
  type OptimisticHandle,
  type OptimisticRead,
  type OptimisticSubmit,
  report,
  UTILS_PATH,
} from "./engine";
import { mutationMarker } from "./pending";
import type { OptimisticUpdate } from "./types";

export type { OptimisticEngine } from "./engine";
export type { OptimisticUpdate, OptimisticWrite } from "./types";

export interface OptimisticOptions {
  /**
   * The only `QueryClient` this engine shows writes in. Needed when two of them are live for one rspc
   * client and cache primitive values, such as a count: a value alone does not say which cache it is
   * from. `<RspcProvider>` fills it in from the nearest `QueryClientProvider`.
   */
  queryClient?: QueryClient | undefined;
}

// Replaced by bundlers. Declared here so that applications need no Node types.
declare const process: { readonly env: { readonly NODE_ENV?: string } };

type Apply = (data: unknown, queryInput: unknown) => unknown;
interface Rule {
  readonly type: "query" | "infinite";
  /** Hash of the base key and the procedure path. */
  readonly path: string;
  readonly apply: Apply;
}

/** One submitted call, with its rules and identity as they were at that moment. */
interface Write {
  readonly mutation: Mutation;
  /** Identifies the options that issued the call, also in adapters that build their own context. */
  readonly marker: object;
  readonly ids: Readonly<Record<string, unknown>>;
  readonly rules: Rule[];
  readonly revisionOf: OptimisticSubmit["revisionOf"];
  /** Set while the server may have the write: from dispatch, unless it was certainly refused. */
  sent?: number | undefined;
  /** When its last attempt was over, whatever the result. */
  acked?: number | undefined;
  change?: { scope?: string | undefined; rev?: string | undefined } | undefined;
  uncertain?: boolean;
  /** The mutation settled, so every read it asked for has been started. */
  settled?: boolean;
}

/** Server data of one query, and when it was read. */
interface Snapshot {
  readonly data: unknown;
  /** The read started after this. */
  readonly start: number;
  readonly arrived: number;
}

/** A query that some write changes on screen. */
interface Entry {
  latest: Snapshot;
  /** The last data known to contain none of `writes`. */
  base?: Snapshot;
  readonly writes: Set<Write>;
  view?: { readonly value: unknown } | undefined;
}

type Keyed = { type?: string; skipped?: boolean; context?: Record<string, unknown> } | undefined;

const rulesFor = ({ rules, ids }: Write, { queryKey }: Query) => {
  const meta = queryKey.at(-1) as Keyed;
  // Every identity the query declares must be the one the write was issued under. A rule names a
  // procedure only, so the view it was written with cannot reach into another tenant's data.
  if (!meta?.type || !Object.entries(meta.context ?? {}).every(([k, id]) => ids[k] === id)) {
    return [];
  }
  const path = hashKey(queryKey.slice(0, -1));
  return rules.filter((rule) => rule.type === meta.type && rule.path === path);
};

/** Whether nothing that could still bring news about the write is on its way to the query. */
const isCurrent = ({ state }: Query) => state.fetchStatus === "idle" && !state.isInvalidated;

/** Whether `data`, the query's latest, was certainly read after `write` took effect. */
function contains(query: Query, { start }: Snapshot, write: Write) {
  if (write.acked !== undefined && write.acked <= start) return true;
  if (write.settled && isCurrent(query)) return true;
  const fresh = write.change?.rev !== undefined && write.revisionOf?.(query);
  if (!fresh || fresh.scope !== write.change!.scope) return false;
  const read = parseRevision(fresh.rev);
  const written = parseRevision(write.change!.rev);
  // Only this direction is proof. A lower revision may still include the write's effect, because
  // the head is captured before the read runs.
  return !!read && read.epoch === written?.epoch && read.seq >= written.seq;
}

/** Whether `data` was certainly read before `write` could have taken effect. */
const misses = ({ arrived }: Snapshot, write: Write) =>
  write.sent === undefined || arrived <= write.sent;

/**
 * The writes in flight in one `QueryClient`, and what its queries look like with them.
 *
 * The query cache keeps server data only. A query that a write changes gets an {@link Entry}, and
 * `select` shows its base with the writes applied. A read that lands while a write is unanswered may
 * or may not contain it, and nobody can tell, so such data is held back until it is known to contain
 * every write or until the write is known to be absent. Until then the last unambiguous data stays,
 * with every write on top. Reducers therefore need not be idempotent, and writes need no `scope`.
 */
class OptimisticState {
  readonly entries = new Map<Query, Entry>();
  readonly #writes = new Set<Write>();
  readonly #started = new WeakMap<Query, number>();
  readonly #attempts = new WeakMap<MutationFunctionContext, Write>();
  #now = 0;
  #submitting: ((mutation: Mutation) => boolean) | undefined;

  constructor(readonly client: QueryClient) {
    client.getMutationCache().subscribe((event) => {
      const { type, mutation } = event;
      if (type === "updated" && event.action.type === "pending") this.#submitting?.(mutation);
      const write = mutation && this.#find((w) => w.mutation === mutation);
      if (!write) return;
      const { status } = mutation.state;
      // Refused, or never sent: roll back at once. The same if its cache was cleared.
      if (type === "removed" ? status === "pending" : status === "error" && !write.sent) {
        this.#settle(write, true);
      } else if (type === "updated" && status !== "pending") {
        // Solid Query runs `onSuccess` after this event. Let it start the reads it wants.
        setTimeout(() => {
          write.settled = true;
          this.#settle(write);
        });
      }
    });
    client.getQueryCache().subscribe((event) => {
      const { query, type } = event;
      if (type === "removed") {
        this.entries.delete(query);
        this.#show(query);
        return;
      }
      if (type === "observerAdded") this.#show(query);
      if (type !== "updated") return;
      const { data, fetchMeta } = query.state;
      const entry = this.entries.get(query);
      const { action } = event;
      if (action.type === "fetch") this.#started.set(query, ++this.#now);
      else if (data === undefined) {
        this.entries.delete(query);
        this.#show(query);
      } else if (action.type === "success") {
        // Another page does not make the pages before it any newer.
        const more = !action.manual && (fetchMeta as { fetchMore?: unknown } | null)?.fetchMore;
        this.arrive(
          query,
          // A value the application writes is the newest there is.
          action.manual
            ? undefined
            : ((more ? entry?.latest.start : this.#started.get(query)) ?? 0),
        );
      } else if (action.type === "setState" && data !== entry?.latest.data) this.arrive(query, 0);
      else if (entry) this.#update(query, entry);
    });
  }

  #find(test: (write: Write) => boolean) {
    for (const write of this.#writes) if (test(write)) return write;
    return undefined;
  }

  /** New data in a query, read after `start`. */
  arrive(query: Query, start = ++this.#now) {
    const latest = { data: query.state.data, start, arrived: ++this.#now };
    let entry = this.entries.get(query);
    if (!entry) {
      const writes = [...this.#writes].filter((write) => rulesFor(write, query).length);
      if (!writes.length) return this.#show(query);
      entry = { latest, writes: new Set(writes) };
      this.entries.set(query, entry);
    }
    entry.latest = latest;
    this.#update(query, entry);
  }

  /** Decide what the query shows, now that its data or what is known about a write changed. */
  #update(query: Query, entry: Entry) {
    const { latest, writes } = entry;
    const open = [...writes].filter((write) => !contains(query, latest, write));
    const raced = open.filter((write) => !misses(latest, write));
    // Without a base there is nothing to hold on to. Showing a write twice is worse than late.
    if (!raced.length || !entry.base) {
      entry.base = latest;
      writes.clear();
      for (const write of open) if (!raced.includes(write)) writes.add(write);
      if (!writes.size) this.entries.delete(query);
    }
    entry.view = undefined;
    this.#show(query);
  }

  #settle(write: Write, dropped = false) {
    if (dropped || write.settled) this.#writes.delete(write);
    notifyManager.batch(() => {
      for (const [query, entry] of this.entries) {
        if (dropped ? entry.writes.delete(write) : entry.writes.has(write)) {
          this.#update(query, entry);
        }
      }
    });
  }

  /** Make mounted observers run `select` again. They memoize it by reference. */
  #show(query: Query) {
    for (const observer of query.observers) {
      const { select, queryFn } = observer.options;
      const handle = handleOf(select);
      if (handle) {
        const active = this.entries.has(query);
        if (active) shown.add(observer);
        if (active || shown.delete(observer)) {
          observer.setOptions({ ...observer.options, select: selectorOf(handle, this.client) });
        }
      } else if (process.env.NODE_ENV !== "production" && injected.has(queryFn as object)) {
        warnOnce(
          query.queryHash,
          `"${query.queryHash}" does not show optimistic writes, because its \`select\` was replaced after \`queryOptions()\`. Pass \`select\` to \`queryOptions({ select })\`, or opt out with \`optimistic: false\`.`,
        );
      }
    }
    notifyListeners(query);
  }

  submit(params: OptimisticSubmit, variables: unknown, ctx: MutationFunctionContext) {
    const { author, runtime, baseKey, revisionOf } = params;
    const marker = mutationMarker(ctx.mutationKey!);
    const start = (mutation: Mutation) => {
      if (
        mutation.state.status !== "pending" ||
        !Object.is(mutation.state.variables, variables) ||
        !mutation.options.mutationKey ||
        mutationMarker(mutation.options.mutationKey) !== marker ||
        this.#find((write) => write.mutation === mutation)
      ) {
        return false;
      }
      this.#submitting = undefined;
      const write: Write = {
        mutation,
        marker,
        ids: runtime.context.bound.ids ?? {},
        rules: [],
        revisionOf,
      };
      const rule = (type: Rule["type"]) => (target: unknown, apply: Apply) => {
        const path = (target as Record<symbol, readonly string[]>)[UTILS_PATH];
        write.rules.push({ type, path: hashKey([...baseKey, ...path]), apply });
      };
      author(
        { input: variables as never, seq: mutation.mutationId },
        Object.assign(rule("query"), { infinite: rule("infinite") }) as OptimisticUpdate,
      );
      this.#attempts.set(ctx, write);
      this.#writes.add(write);
      notifyManager.batch(() => {
        for (const query of this.client.getQueryCache().getAll()) {
          const { data } = query.state;
          if (data === undefined || !rulesFor(write, query).length) continue;
          let entry = this.entries.get(query);
          if (!entry) {
            const latest = { data, start: 0, arrived: ++this.#now };
            entry = { latest, base: latest, writes: new Set() };
            this.entries.set(query, entry);
          }
          entry.writes.add(write);
          entry.view = undefined;
          this.#show(query);
        }
      });
      return true;
    };
    // TanStack calls `onMutate` for a mutation that is in the cache already. Solid Query calls it
    // right before it builds the mutation, in the same tick.
    if (!this.client.getMutationCache().getAll().some(start)) {
      this.#submitting = start;
      queueMicrotask(() => {
        if (this.#submitting === start) this.#submitting = undefined;
      });
    }
  }

  /**
   * The write behind a call of its `mutationFn`.
   *
   * TanStack passes one context object to `onMutate` and to every attempt, which makes this exact.
   * Solid Query passes its own to `onMutate`. There, calls that share options and input are matched
   * in order until TanStack provides `ctx.mutationId` (TanStack/query#12870). Mixing up two equal
   * calls is harmless here: they change the screen in the same way.
   */
  #claim(ctx: MutationFunctionContext, variables: unknown) {
    const own = this.#attempts.get(ctx);
    if (own) return own;
    const { mutationId, mutationKey } = ctx as MutationFunctionContext & { mutationId?: number };
    const write = this.#find((w) =>
      mutationId !== undefined
        ? w.mutation.mutationId === mutationId
        : !!mutationKey &&
          w.marker === mutationMarker(mutationKey) &&
          w.sent === undefined &&
          !w.mutation.state.isPaused &&
          Object.is(w.mutation.state.variables, variables),
    );
    if (write) this.#attempts.set(ctx, write);
    return write;
  }

  track(ctx: MutationFunctionContext, variables: unknown) {
    const write = this.#claim(ctx, variables);
    if (!write) return undefined;
    write.sent ??= ++this.#now;
    write.acked = undefined;
    return (attempt: MutationAttempt) => {
      if (!attempt.ok && attempt.error.write === "rejected" && !write.uncertain) {
        // Certainly not written. A retry starts over, and until then the write is on no server.
        write.sent = undefined;
      } else {
        write.uncertain = !attempt.ok;
        write.acked = ++this.#now;
        write.change = attempt.ok ? attempt.value.change : attempt.change;
      }
      this.#settle(write);
    };
  }
}

const states = new WeakMap<QueryClient, OptimisticState>();
const stateOf = (client: QueryClient) => {
  let state = states.get(client);
  if (!state) states.set(client, (state = new OptimisticState(client)));
  return state;
};
/** The query clients seen with an rspc client. `select` receives data without its `QueryClient`. */
const clients = new WeakMap<object, Set<WeakRef<QueryClient>>>();
/** Told whenever what a query shows may have changed, indexed by query hash / key hash. */
const listeners = new Map<string, Set<(query: Query) => void>>();
/** Observers that were given a projection, and so must be told when it ends. */
const shown = new WeakSet<object>();
/** `queryFn`s issued together with an injected `select`. */
const injected = new WeakSet<object>();
const selectorOf = (handle: OptimisticHandle, client?: QueryClient) =>
  Object.assign(
    function (this: unknown, data: unknown) {
      return handle.select(data, client, this);
    },
    { [OPTIMISTIC]: handle },
  );
const handleOf = (select: unknown) =>
  (select as { [OPTIMISTIC]?: OptimisticHandle } | undefined)?.[OPTIMISTIC];

const safeHash = (key: readonly unknown[]) => {
  try {
    return hashKey(key);
  } catch {
    return "";
  }
};

function notifyListeners(query: Query) {
  const h = query.queryHash;
  const k = safeHash(query.queryKey);
  for (const key of k && k !== h ? [h, k] : [h]) {
    const subs = listeners.get(key);
    if (!subs) continue;
    for (const fn of Array.from(subs)) {
      try {
        fn(query);
      } catch (error) {
        report(error);
      }
    }
  }
}

const warned = new Set<string>();
function warnOnce(key: string, message: string) {
  if (warned.has(key)) return;
  warned.add(key);
  console.warn(`[rspc] ${message}`);
}

function pickClient(hits: [QueryClient, Query][]) {
  if (hits.length < 2) return hits[0];
  if (
    process.env.NODE_ENV !== "production" &&
    hits.some(([c, q]) => states.get(c)?.entries.has(q))
  ) {
    warnOnce(
      `clients:${hits[0][1].queryHash}`,
      `Two QueryClients hold the same value for "${hits[0][1].queryHash}", so an optimistic write is not shown there. Create one engine per QueryClient with \`optimistic({ queryClient })\`, or use <RspcProvider>.`,
    );
  }
  return undefined;
}

function register(client: QueryClient, { root }: ClientRuntime) {
  let known = clients.get(root);
  if (!known) clients.set(root, (known = new Set()));
  for (const ref of known) {
    const other = ref.deref();
    if (other === client) return;
    if (!other) known.delete(ref);
  }
  known.add(new WeakRef(client));
}

function createHandle(
  { runtime, queryKey, queryFn, queryInput, select: user, queryKeyHashFn }: OptimisticRead,
  pinned: QueryClient | undefined,
): OptimisticHandle {
  const keyId = queryKeyHashFn ? queryKeyHashFn(queryKey) : safeHash(queryKey);
  const find = (matches: (query: Query) => boolean, only = pinned, caller?: unknown) => {
    const opts =
      caller && typeof caller === "object" ? (caller as Record<string, unknown>) : undefined;
    const callerHash = typeof opts?.queryHash === "string" ? opts.queryHash : undefined;
    const hits: [QueryClient, Query][] = [];
    for (const client of only
      ? [only]
      : [...(clients.get(runtime.root) ?? [])].map((r) => r.deref())) {
      const hash =
        callerHash ??
        client?.defaultQueryOptions({
          queryKey,
          ...(queryKeyHashFn ? { queryKeyHashFn } : {}),
        }).queryHash;
      const query = hash ? client?.getQueryCache().get(hash) : undefined;
      if (query && matches(query)) hits.push([client!, query]);
    }
    if (only || !hits.length) return hits[0];
    const owned = hits.filter(
      ([, q]) =>
        q.options.queryFn === queryFn ||
        q.observers.some(
          (o) => o.options.queryFn === queryFn || handleOf(o.options.select) === handle,
        ),
    );
    if (owned.length) return pickClient(owned);
    if (!opts?.["_defaulted"]) return pickClient(hits);
    if (!opts["_optimisticResults"]) return undefined;
    return pickClient(
      hits.filter(([, q]) => q.observers.some((o) => handleOf(o.options.select) !== undefined)),
    );
  };
  const project = (data: unknown, boundClient?: QueryClient, callerOptions?: unknown) => {
    const [client, query] =
      find(({ state }) => Object.is(state.data, data), boundClient ?? pinned, callerOptions) ?? [];
    const entry = query && states.get(client!)?.entries.get(query);
    if (!query || !entry?.base) return data;
    if (!entry.view) {
      let value = entry.base.data;
      const writes = [...entry.writes].toSorted(
        (a, b) => a.mutation.mutationId - b.mutation.mutationId,
      );
      for (const write of writes) {
        for (const { apply } of rulesFor(write, query)) {
          try {
            value = apply(value, queryInput);
          } catch (error) {
            report(error);
          }
        }
      }
      entry.view = { value: replaceEqualDeep(entry.base.data, value) };
    }
    return entry.view.value;
  };
  const select = (data: unknown, boundClient?: QueryClient, callerOptions?: unknown) => {
    const projected = project(data, boundClient, callerOptions);
    return user ? user(projected) : projected;
  };
  const handle: OptimisticHandle = {
    select,
    subscribe(listener) {
      if (!keyId) return () => {};
      let set = listeners.get(keyId);
      if (!set) listeners.set(keyId, (set = new Set()));
      set.add(listener);
      return () => {
        set.delete(listener);
        if (!set.size) listeners.delete(keyId);
      };
    },
    read(client) {
      const [owner, query] = find(({ state }) => state.data !== undefined, client ?? pinned) ?? [];
      if (!query) return undefined;
      const active = !!states.get(owner!)?.entries.has(query);
      return { active, value: select(query.state.data, owner) };
    },
  };
  return handle;
}

const off = () => environmentManager.isServer();

function create(queryClient: QueryClient | undefined): OptimisticEngine {
  return Object.freeze({
    queryClient,
    pin: (client: QueryClient | undefined) => create(queryClient ?? client),
    attach(client: QueryClient, runtime: ClientRuntime) {
      if (off()) return;
      register(client, runtime);
      stateOf(client);
    },
    select(read: OptimisticRead) {
      if (off()) return read.select;
      const handle = createHandle(read, queryClient);
      injected.add(read.queryFn);
      return selectorOf(handle);
    },
    submit(params: OptimisticSubmit, variables: unknown, ctx: MutationFunctionContext) {
      if (off()) return;
      register(ctx.client, params.runtime);
      stateOf(ctx.client).submit(params, variables, ctx);
    },
    track: (ctx: MutationFunctionContext, variables: unknown) =>
      states.get(ctx.client)?.track(ctx, variables),
    refreshed: (client: QueryClient, query: Query) => states.get(client)?.arrive(query),
  });
}

/**
 * Shows writes in query data before the server confirms them. Pass it to
 * `createTanstackQueryUtils(client, { optimistic: optimistic() })` and say on the mutation what it
 * changes:
 *
 * ```ts
 * api.todos.create.mutationOptions({
 *   optimistic: ({ input, seq }, update) => {
 *     update(api.todos.list, (todos) => [...todos, { id: -seq, done: false, ...input }]);
 *     update(api.todos.count, (n) => n + 1);
 *   },
 * });
 * ```
 *
 * `useQuery`, `useSuspenseQuery`, `useInfiniteQuery` and `useQueries` with rspc options then show the
 * write at once. The query cache is never written to, so there is nothing to roll back by hand. In
 * Solid 2, wrap the hooks with `optimisticReads` from `@rspc/tanstack-query/solid`.
 */
export function optimistic(options?: OptimisticOptions): OptimisticEngine {
  return create(options?.queryClient);
}
