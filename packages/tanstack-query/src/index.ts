import {
  type Client,
  type ContextBindings,
  type ContextIds,
  type CursorDescriptor,
  clientRuntime,
  isRspcError,
  type Procedures,
  type RspcMutationError,
  RspcTransportError,
  singleFlightEnabled,
  stampMutationError,
  traverseClient,
  type ViewRuntime,
  viewRuntimeKey,
  type WireCodec,
  withContext,
} from "@rspc/client";
import {
  experimental_streamedQuery,
  hashKey,
  type MutationFunctionContext,
  type Query,
  type QueryFilters,
  type QueryFunctionContext,
  skipToken,
} from "@tanstack/query-core";

import {
  assertConsistentRootMode,
  DEFAULT_BASE_KEY,
  type ExecuteMutationParams,
  executePlainMutation,
  type FreshnessEngine,
  isFreshnessEngine,
  type MutationAttempt,
  reconcileWatchers,
  sharesIdentity,
  UTILS_BASE_KEY,
  UTILS_ENGINE,
  UTILS_PATH,
  UTILS_RUNTIME,
} from "./engine";
import {
  buildInfiniteQueryKey,
  buildMutationKey,
  buildPathKey,
  buildQueryKey,
  buildStreamedQueryKey,
  buildSubscriptionKey,
} from "./keys";
import {
  claimMutation,
  isMutationUncertain,
  markMutationUncertain,
  mutationMarker,
  mutationOwners,
  normalizeHeadersKey,
  sameOwner,
} from "./pending";
import { isSkipToken, UTILS_CLIENT } from "./subscription";
import type {
  CreateTanstackQueryUtilsOptions,
  RspcCallOptions,
  StreamedQueryRefetchMode,
  TanstackQueryUtils,
} from "./types";

export { withContext };
export type {
  AttachChangeFeedOptions,
  ChangeFeedHandle,
  ChangeFeedProcedureUtils,
  ChangeFeedSnapshot,
  ChangeFeedState,
  ChangeFeedStatus,
  FreshnessEngine,
} from "./engine";
export type { RspcMutationError };
export * from "./keys";
export { type Pending, type PendingIntent, type PendingProcedure, pending } from "./pending";
export type { PendingRule, PendingRules } from "./pending-view";
export * from "./types";

const METHOD_NAMES = [
  "pathFilter",
  "queryKey",
  "queryFilter",
  "infiniteQueryKey",
  "infiniteQueryFilter",
  "queryOptions",
  "infiniteQueryOptions",
  "mutationKey",
  "mutationOptions",
  "subscriptionKey",
  "streamedQueryKey",
  "streamedQueryOptions",
  "subscribe",
] as const;
type MethodName = (typeof METHOD_NAMES)[number];
const UTIL_METHODS = new Set<string>(METHOD_NAMES);

type BuilderOptions = {
  input?: unknown;
  rspc?: RspcCallOptions | undefined;
  refetchMode?: StreamedQueryRefetchMode | undefined;
  reducerKey?: string;
  pagerKey?: string;
  cursor?: WireCodec<unknown, unknown> | undefined;
  reducer?: ((acc: unknown, chunk: unknown) => unknown) | undefined;
  initialValue?: unknown;
  [key: string]: unknown;
};

type SubscriptionMethod = {
  subscribe: (input: unknown, opts?: unknown) => { unsubscribe: () => void };
};

// Keep the raw client contract intact. TanStack promises an RspcError to its
// callbacks, even when a local context provider throws an arbitrary value.
function adapterError(cause: unknown, signal?: AbortSignal): never {
  if (signal?.aborted || isRspcError(cause)) throw cause;
  throw new RspcTransportError("rspc call failed locally", { cause });
}

// Use the same JSON value for the key, transport and refresh request. Reading
// a reactive object or invoking toJSON again at fetch time can change it.
function snapshotInput(input: unknown): unknown {
  if (input === null || typeof input !== "object") return input;
  const json = JSON.stringify(input);
  return json === undefined ? undefined : JSON.parse(json);
}

// Keep duplicate tuple headers and support structural Headers implementations.
function copyHeaders(
  headers: RspcCallOptions["headers"],
): Record<string, string> | [string, string][] | undefined {
  if (!headers) return;
  if (Array.isArray(headers)) return headers.map(([key, value]): [string, string] => [key, value]);
  if (typeof headers.forEach !== "function") return { ...(headers as Record<string, string>) };
  const entries: [string, string][] = [];
  headers.forEach((value, key) => {
    entries.push([key, value]);
  });
  return Object.fromEntries(entries);
}

function hasOverrides({ method, headers }: RspcCallOptions) {
  return method !== undefined || (headers && Object.keys(headers).length > 0);
}

function samePath(a: readonly string[], b: readonly string[]) {
  return a.length === b.length && a.every((part, i) => part === b[i]);
}

function includesPath(paths: readonly (readonly string[])[] | undefined, path: readonly string[]) {
  return !!paths?.some((parts) => samePath(parts, path));
}

function readCursorPath(page: unknown, segments: readonly string[]): unknown {
  let cur: unknown = page;
  for (const seg of segments) {
    if (cur === null || typeof cur !== "object" || !Object.hasOwn(cur, seg)) {
      return undefined;
    }
    cur = (cur as Record<string, unknown>)[seg];
  }
  return cur;
}

function createProxyTarget() {
  // Fresh target per proxy avoids shared module-level mutable state.
  return () => {};
}

interface NormalizedInfinite {
  readonly build: (param: unknown) => unknown;
  readonly initialPageParam: unknown;
  readonly getNextPageParam:
    | ((
        lastPage: unknown,
        allPages: unknown[],
        lastPageParam: unknown,
        allPageParams: unknown[],
      ) => unknown)
    | undefined;
  readonly getPreviousPageParam:
    | ((
        firstPage: unknown,
        allPages: unknown[],
        firstPageParam: unknown,
        allPageParams: unknown[],
      ) => unknown)
    | undefined;
  readonly serverStepCompatible: boolean;
}

function normalizeInfinite(
  path: readonly string[],
  cursor: CursorDescriptor | undefined,
  raw: BuilderOptions,
  requirePager: boolean,
): NormalizedInfinite | undefined {
  const customNext =
    typeof raw.getNextPageParam === "function"
      ? (raw.getNextPageParam as NormalizedInfinite["getNextPageParam"])
      : undefined;
  const customPrev =
    typeof raw.getPreviousPageParam === "function"
      ? (raw.getPreviousPageParam as NormalizedInfinite["getPreviousPageParam"])
      : undefined;

  if (typeof raw.input === "function") {
    return {
      build: raw.input as (param: unknown) => unknown,
      initialPageParam: raw.initialPageParam,
      getNextPageParam: customNext,
      getPreviousPageParam: customPrev,
      serverStepCompatible: cursor === undefined,
    };
  }
  if (!cursor) {
    if (!requirePager) return undefined;
    throw new TypeError(
      `infiniteQueryOptions at "${path.join(".")}" requires either a declarative cursor on the Rust query (.cursor(...) / .paginated(...)) or a manual \`input: (pageParam) => ...\` function.`,
    );
  }
  const hasExplicitInitial = "initialPageParam" in raw && raw.initialPageParam !== undefined;
  if (!hasExplicitInitial && cursor.initial === "required") {
    if (!requirePager) return undefined;
    throw new TypeError(
      `infiniteQueryOptions at "${path.join(".")}" requires an explicit initialPageParam because "${cursor.field}" is required and non-nullable.`,
    );
  }

  const codec = raw.cursor;
  const filters =
    raw.input && typeof raw.input === "object" ? { ...(raw.input as Record<string, unknown>) } : {};
  const extract = (segs: readonly string[]) => (page: unknown) => {
    const val = readCursorPath(page, segs);
    return val === null || val === undefined ? undefined : codec ? codec.encode(val) : val;
  };
  return {
    build: (param: unknown) =>
      param === null && cursor.initial === "omit"
        ? { ...filters }
        : {
            ...filters,
            [cursor.field]:
              param !== null && param !== undefined && codec ? codec.decode(param) : param,
          },
    initialPageParam: hasExplicitInitial ? raw.initialPageParam : null,
    getNextPageParam: customNext ?? extract(cursor.next),
    getPreviousPageParam: customPrev ?? (cursor.previous ? extract(cursor.previous) : undefined),
    serverStepCompatible: !customNext && !customPrev,
  };
}

/**
 * Create framework-agnostic TanStack Query v5 option builders (`queryOptions`,
 * `infiniteQueryOptions`, `mutationOptions`, `streamedQueryOptions`, `queryKey`,
 * `pathFilter`, `subscribe`) wrapping an `@rspc/client` client.
 *
 * `withContext(utils, { ... })` derives an immutable view for procedures that declare call context.
 *
 * Plain RPC apps pay only for lightweight option builders and ordinary path/input
 * invalidation. For causal freshness, ETags, single-flight refreshes, or live
 * `change_feed()` subscriptions, inject `freshness()` from `@rspc/tanstack-query/freshness`.
 */
export function createTanstackQueryUtils<
  P extends Procedures,
  B = unknown,
  Sub extends boolean = true,
>(
  client: Client<P, B, Sub>,
  options?: CreateTanstackQueryUtilsOptions,
): TanstackQueryUtils<P, B, Sub> {
  const runtime = clientRuntime(client);
  const freshnessOpt = options?.freshness;
  const engine: FreshnessEngine | undefined = isFreshnessEngine(freshnessOpt)
    ? freshnessOpt
    : undefined;
  if (freshnessOpt !== undefined && freshnessOpt !== false && !engine) {
    throw new TypeError(
      'Expected `freshness` option to be a FreshnessEngine from freshness() ("@rspc/tanstack-query/freshness") or `false`.',
    );
  }

  const serverUsesFreshnessOrSfm = Boolean(
    runtime.features?.freshness ||
    runtime.freshness?.queries.some((q) => q.reads.length > 0 || q.maxAgeMs !== undefined) ||
    runtime.singleFlight?.queries.length ||
    runtime.singleFlight?.mutations.length,
  );
  if (serverUsesFreshnessOrSfm && freshnessOpt === undefined) {
    throw new TypeError(
      'This rspc router declares freshness or single-flight metadata. Pass `freshness: freshness()` from "@rspc/tanstack-query/freshness" to createTanstackQueryUtils(), or pass `freshness: false` to opt into conservative invalidation.',
    );
  }
  assertConsistentRootMode(runtime.root, engine !== undefined);

  const policy = engine?.singleFlight;
  const { maxReads, maxCandidates, timeoutMs, maxInfinitePages } =
    typeof policy === "object" ? policy : {};
  const limits = { maxReads, maxCandidates, timeoutMs, maxInfinitePages };
  const sfEnabled =
    engine !== undefined &&
    (policy === true ||
      maxReads !== undefined ||
      maxCandidates !== undefined ||
      timeoutMs !== undefined ||
      maxInfinitePages !== undefined);
  const manifest = sfEnabled && singleFlightEnabled(limits) ? runtime.singleFlight : undefined;
  const freshnessQueryOf = (path: readonly string[]) =>
    runtime.freshness?.queries.find((q) => samePath(q.path, path));
  const baseKey = [...(options?.baseKey ?? DEFAULT_BASE_KEY)];

  function prepareRead(
    path: readonly string[],
    kind: "query" | "infinite" | "streamed",
    opts: BuilderOptions,
    { requirePager = false, partial = false } = {},
  ) {
    const { input, rspc, singleFlight, pagerKey, reducerKey, cursor: _cursorCodec, ...rest } = opts;
    if (
      kind === "streamed" &&
      rest.reducer !== undefined &&
      (typeof reducerKey !== "string" || !reducerKey.trim())
    ) {
      throw new TypeError("Custom streamed query reducers require a nonempty reducerKey");
    }
    const selection = runtime.context.select(path);
    const { ids, unbound, idle } = selection;
    const keyContext = partial ? { ...selection, unbound: [] } : selection;
    const call = {
      method: rspc?.method,
      headers: copyHeaders(rspc?.headers),
    };

    const cursorDesc = kind === "infinite" ? runtime.cursorOf(path) : undefined;
    const isExactInfinite =
      kind === "infinite" &&
      (requirePager ||
        typeof input === "function" ||
        "initialPageParam" in opts ||
        cursorDesc !== undefined);

    const normalized = isExactInfinite
      ? normalizeInfinite(path, cursorDesc, opts, requirePager)
      : undefined;

    const page = normalized
      ? {
          initialPageParam: snapshotInput(normalized.initialPageParam),
          ...(pagerKey !== undefined && { pagerKey }),
        }
      : undefined;
    const initial = page?.initialPageParam;
    if (page && normalized) {
      rest.initialPageParam = initial;
      if (normalized.getNextPageParam) rest.getNextPageParam = normalized.getNextPageParam;
      if (normalized.getPreviousPageParam)
        rest.getPreviousPageParam = normalized.getPreviousPageParam;
    }
    const build = normalized?.build;
    const request = {
      path,
      input: snapshotInput(runtime.encodeInput(path, build ? build(initial) : input)),
    };
    const queryKey =
      kind === "infinite"
        ? buildInfiniteQueryKey(baseKey, path, request.input, keyContext, page)
        : kind === "streamed"
          ? buildStreamedQueryKey(
              baseKey,
              path,
              request.input,
              keyContext,
              rest.reducer === undefined ? undefined : reducerKey,
            )
          : buildQueryKey(baseKey, path, request.input, keyContext);

    // Hydration and framework adapters can copy an object page parameter.
    function inputFor(param: unknown) {
      if (
        !build ||
        param === initial ||
        (param !== null && typeof param === "object" && hashKey([param]) === hashKey([initial]))
      )
        return request.input;
      return snapshotInput(runtime.encodeInput(path, build(param)));
    }

    const freshnessMeta = freshnessQueryOf(path);
    const refresh =
      engine !== undefined &&
      !idle &&
      unbound.length === 0 &&
      (kind === "query" ||
        (kind === "infinite" &&
          freshnessMeta?.paginated === true &&
          normalized?.serverStepCompatible !== false)) &&
      singleFlight !== false &&
      includesPath(manifest?.queries, path) &&
      !hasOverrides(call);
    return {
      queryKey,
      request,
      call,
      ids,
      inputFor,
      rest,
      refresh,
      initial,
      freshnessMeta,
      idle,
    };
  }

  /** Match this view's identity where an entry has one. Waiting keys match no entry that declares them. */
  function pathFilter(path: readonly string[], filters: Omit<QueryFilters, "queryKey">) {
    const queryKey = buildPathKey(baseKey, path);
    const { ids, waitingFor } = runtime.context.bound;
    if (!ids && !waitingFor.length) return { ...filters, queryKey };
    const { predicate } = filters;
    return {
      ...filters,
      queryKey,
      predicate(query: Query) {
        const { context } = (query.queryKey.at(-1) ?? {}) as { context?: ContextIds };
        return (
          (!ids || sharesIdentity(context, ids)) &&
          !(context && waitingFor.some((key) => Object.hasOwn(context, key))) &&
          (predicate?.(query) ?? true)
        );
      },
    };
  }

  function mutationKey(path: readonly string[], headers?: ReturnType<typeof copyHeaders>) {
    // Projected to the mutation's declared keys so unrelated context changes do not reset
    // an in-flight `useMutation` observer (Decision 3A).
    const key = buildMutationKey(baseKey, path, runtime.context.select(path));
    mutationOwners.set(mutationMarker(key), {
      root: runtime.root,
      runtime,
      operation: hashKey([baseKey, path]),
      keyHash: hashKey(key),
      headersKey: normalizeHeadersKey(headers),
    });
    return key;
  }

  function createProxy(path: readonly string[]): unknown {
    const target = createProxyTarget();

    return new Proxy(target, {
      get(_, key) {
        if (typeof key !== "string") {
          if (key === Symbol.toStringTag) return "rspcTanstackQueryUtils";
          if (key === UTILS_CLIENT) return runtime.root;
          if (key === UTILS_RUNTIME) return runtime;
          if (key === UTILS_BASE_KEY) return baseKey;
          if (key === UTILS_ENGINE) return engine;
          if (key === UTILS_PATH) return path;
          if (key === viewRuntimeKey) {
            return {
              context: runtime.context,
              bind(bindings: ContextBindings) {
                const view = runtime.bind(bindings).client as Client<P, B, Sub>;
                // Keep the position so a namespace can be bound on its own.
                return path.reduce<any>(
                  (node, segment) => node[segment],
                  createTanstackQueryUtils(view, options),
                );
              },
            } satisfies ViewRuntime;
          }
          return undefined;
        }
        if (key === "then" || key === "toJSON") {
          return undefined;
        }
        if (key === "toString" || key === "valueOf") {
          return () => `[rspcTanstackQueryUtils ${path.join(".")}]`;
        }
        return createProxy([...path, key]);
      },
      apply(_1, _2, args) {
        const method = path[path.length - 1];
        if (!method || !UTIL_METHODS.has(method)) {
          throw new Error(`Invalid @rspc/tanstack-query call at path "${path.join(".")}"`);
        }
        const procPath = path.slice(0, -1);
        return dispatch(procPath, method as MethodName, args[0]);
      },
    });
  }

  function dispatch(path: readonly string[], method: MethodName, arg: unknown): unknown {
    const opts = (isSkipToken(arg) ? {} : (arg ?? {})) as BuilderOptions;
    switch (method) {
      case "pathFilter":
        return pathFilter(path, opts as Omit<QueryFilters, "queryKey">);

      case "queryFilter": {
        const { queryKey, rest, idle } = prepareRead(path, "query", opts, { partial: true });
        return idle ? { ...rest, queryKey, predicate: () => false } : { ...rest, queryKey };
      }

      case "infiniteQueryFilter": {
        const { input, rspc: _r, singleFlight: _sf, ...rest } = opts;
        const selection = runtime.context.select(path);
        const { idle } = selection;
        const encoded =
          input !== undefined ? snapshotInput(runtime.encodeInput(path, input)) : undefined;
        const queryKey = buildInfiniteQueryKey(baseKey, path, encoded, {
          ...selection,
          unbound: [],
        });
        return idle ? { ...rest, queryKey, predicate: () => false } : { ...rest, queryKey };
      }

      case "queryKey":
        return prepareRead(path, "query", opts).queryKey;
      case "infiniteQueryKey":
        return prepareRead(path, "infinite", opts).queryKey;
      case "streamedQueryKey":
        return prepareRead(path, "streamed", opts).queryKey;

      case "subscriptionKey":
        return buildSubscriptionKey(
          baseKey,
          path,
          runtime.encodeInput(path, opts.input),
          runtime.context.select(path),
        );

      case "queryOptions":
      case "infiniteQueryOptions": {
        const infinite = method === "infiniteQueryOptions";
        if (isSkipToken(arg)) {
          const queryKey = infinite
            ? buildInfiniteQueryKey(baseKey, path, undefined, true)
            : buildQueryKey(baseKey, path, undefined, true);
          return infinite
            ? {
                queryKey,
                queryFn: arg,
                initialPageParam: undefined,
                getNextPageParam: () => undefined,
              }
            : { queryKey, queryFn: arg };
        }
        const hasCursor = infinite && runtime.cursorOf(path) !== undefined;
        if (infinite && !hasCursor && (!arg || typeof arg !== "object")) {
          throw new Error(`infiniteQueryOptions at "${path.join(".")}" requires an options object`);
        }
        const {
          queryKey,
          request,
          call,
          ids,
          inputFor,
          rest,
          refresh,
          initial,
          freshnessMeta,
          idle,
        } = prepareRead(path, infinite ? "infinite" : "query", opts, { requirePager: infinite });
        const queryFn = idle
          ? skipToken
          : engine
            ? async ({
                client: qClient,
                signal,
                pageParam,
                queryKey: own,
              }: QueryFunctionContext) => {
                try {
                  return await engine.executeQuery({
                    client: qClient,
                    runtime,
                    baseKey,
                    path: request.path,
                    // The executing query's own key object identifies it under any hash function.
                    queryKey: own ?? queryKey,
                    input: inputFor(pageParam),
                    call,
                    signal,
                    infinite,
                    pageParam,
                    initialPageParam: initial,
                    inputFor: infinite ? inputFor : undefined,
                  });
                } catch (cause) {
                  adapterError(cause, signal);
                }
              }
            : async ({ signal, pageParam }: QueryFunctionContext) => {
                try {
                  return await runtime.query(request.path, inputFor(pageParam), {
                    ...call,
                    signal,
                  });
                } catch (cause) {
                  adapterError(cause, signal);
                }
              };
        if (refresh && engine && typeof queryFn === "function")
          engine.markQuery(queryFn, {
            runtime,
            queryHash: hashKey(queryKey),
            contextIds: ids,
            request,
            infinite,
            initialPageParam: initial,
            inputFor: infinite ? inputFor : undefined,
            getNextPageParam:
              typeof rest.getNextPageParam === "function"
                ? (rest.getNextPageParam as (
                    lastPage: unknown,
                    allPages: unknown[],
                    lastPageParam: unknown,
                    allPageParams: unknown[],
                  ) => unknown)
                : undefined,
          });
        const staleTimeDefault =
          rest.staleTime === undefined && freshnessMeta?.maxAgeMs !== undefined
            ? { staleTime: freshnessMeta.maxAgeMs }
            : {};
        return { ...staleTimeDefault, ...rest, queryKey, queryFn };
      }

      case "mutationKey":
        return mutationKey(path);

      case "mutationOptions": {
        const { rspc, singleFlight, ...rest } = opts;
        const headers = copyHeaders(rspc?.headers);
        const rspcOpts = { method: rspc?.method, headers };
        const mode: ExecuteMutationParams["mode"] =
          singleFlight !== false &&
          includesPath(manifest?.mutations, path) &&
          !hasOverrides(rspcOpts)
            ? limits
            : includesPath(runtime.singleFlight?.nonInvalidatingMutations, path)
              ? "nonInvalidating"
              : "invalidate";
        const key = mutationKey(path, headers);
        const issued = mutationOwners.get(mutationMarker(key));
        const mutationFn = async (input?: unknown, mutation?: MutationFunctionContext) => {
          const self = mutation && issued && claimMutation(mutation, issued.keyHash, input);
          const owner =
            mutation?.mutationKey && mutationOwners.get(mutationMarker(mutation.mutationKey));
          if (mutation && !sameOwner(owner, issued)) {
            const err = new RspcTransportError(
              "Cannot resume a mutation without its original rspc client, operation and headers",
            );
            throw stampMutationError(
              err,
              self && (isMutationUncertain(self) || (!owner && self.state.failureCount > 0))
                ? "unknown"
                : "rejected",
            );
          }
          // Decision 4A: resume paused writes via the original issuing runtime/provider captured
          // on the live `MutationMarker` rather than the latest recreated view.
          const execRuntime = owner ? owner.runtime : runtime;
          let attempt: MutationAttempt;
          if (!mutation) {
            attempt = await execRuntime.tryMutation(path, input, rspcOpts);
          } else {
            // Pending views on this client stop projecting a write once their data reflects it.
            const params = {
              runtime: execRuntime,
              client: mutation.client,
              baseKey,
              mode,
              path,
              input,
              call: rspcOpts,
              onAttempt: () =>
                self && reconcileWatchers.get(mutation.client)?.(mutation.client, self),
            };
            attempt = await (engine
              ? engine.executeMutation(params)
              : executePlainMutation(params));
          }
          if (!attempt.ok) {
            if (self && attempt.error.write === "unknown") {
              markMutationUncertain(self);
            } else if (self && isMutationUncertain(self) && attempt.error.write === "rejected") {
              throw stampMutationError(attempt.error, "unknown");
            }
            throw attempt.error;
          }
          return attempt.value.data;
        };
        if (issued) mutationOwners.set(mutationFn, issued);
        return { ...rest, mutationKey: key, mutationFn };
      }

      case "streamedQueryOptions": {
        if (isSkipToken(arg)) {
          return {
            queryKey: buildStreamedQueryKey(baseKey, path, undefined, true),
            queryFn: arg,
          };
        }
        const {
          queryKey,
          request,
          call,
          rest: streamOptions,
          idle,
        } = prepareRead(path, "streamed", opts);
        const { refetchMode, reducer, initialValue, ...rest } = streamOptions;
        if (idle) return { ...rest, queryKey, queryFn: skipToken };
        const streamFn = ({ signal }: QueryFunctionContext) =>
          runtime.iterate(request.path, request.input, { ...call, signal });
        const params = { streamFn, refetchMode };
        const queryFn = reducer
          ? experimental_streamedQuery({ ...params, reducer, initialValue })
          : experimental_streamedQuery(params);
        return { ...rest, queryKey, queryFn };
      }

      case "subscribe": {
        const { idle } = runtime.context.select(path);
        if (isSkipToken(arg) || (idle && runtime.hasSubscriptions)) {
          return { unsubscribe() {} };
        }
        const { input, ...subOpts } = opts;
        return (traverseClient(client, path) as SubscriptionMethod).subscribe(input, subOpts);
      }
    }
  }

  return createProxy([]) as TanstackQueryUtils<P, B, Sub>;
}
