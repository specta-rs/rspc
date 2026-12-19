import {
  type Client,
  type ClientRuntime,
  type ContextHeaderValue,
  type CursorDescriptor,
  clientRuntime,
  extractContextIds,
  isRspcError,
  type Procedures,
  type RefreshRequest,
  RspcTransportError,
  singleFlightEnabled,
  traverseClient,
  type WireCodec,
} from "@rspc/client";
import {
  experimental_streamedQuery,
  hashKey,
  type Mutation,
  type MutationFunctionContext,
  type QueryFunctionContext,
} from "@tanstack/query-core";

import {
  assertConsistentRootMode,
  DEFAULT_BASE_KEY,
  executePlainMutation,
  type FreshnessEngine,
  isFreshnessEngine,
  UTILS_BASE_KEY,
  UTILS_ENGINE,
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
import { isSkipToken, UTILS_CLIENT } from "./subscription";
import type {
  CreateTanstackQueryUtilsOptions,
  RspcCallOptions,
  StreamedQueryRefetchMode,
  TanstackQueryUtils,
} from "./types";

export type {
  AttachChangeFeedOptions,
  ChangeFeedHandle,
  ChangeFeedSnapshot,
  ChangeFeedState,
  ChangeFeedStatus,
  FreshnessEngine,
} from "./engine";
export * from "./keys";
export * from "./types";

const METHOD_NAMES = [
  "pathKey",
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

type CallFields = {
  input?: unknown;
  context?: Record<string, ContextHeaderValue | null> | undefined;
};

type BuilderOptions = CallFields & {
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

// TanStack may replace a paused mutation's function when its observer changes.
// Only the issuing client can resume it. A serialized key loses that ownership.
const mutationMarker = (key: readonly unknown[]) => key.at(-1) as object;
type MutationOwner = {
  runtime: ClientRuntime;
  operation: string;
  keyHash: string;
  headers: RspcCallOptions["headers"];
};
const mutationOwners = new WeakMap<object, MutationOwner>();
const sameOwner = (a?: MutationOwner, b?: MutationOwner) =>
  !!a && !!b && a.runtime === b.runtime && a.operation === b.operation && a.headers === b.headers;

// Use the same JSON value for the key, transport and refresh request. Reading
// a reactive object or invoking toJSON again at fetch time can change it.
function snapshotInput(input: unknown): unknown {
  if (input === null || typeof input !== "object") return input;
  const json = JSON.stringify(input);
  return json === undefined ? undefined : JSON.parse(json);
}

// Keep duplicate tuple headers and support structural Headers implementations.
function copyHeaders(headers: RspcCallOptions["headers"]) {
  if (!headers) return;
  if (Array.isArray(headers)) return headers.map(([key, value]): [string, string] => [key, value]);
  if (typeof headers.forEach !== "function") return { ...headers };
  const entries: [string, string][] = [];
  headers.forEach((value, key) => {
    entries.push([key, value]);
  });
  return Object.fromEntries(entries);
}

function hasOverrides({ method, headers }: RspcCallOptions) {
  return method !== undefined || (headers && Object.keys(headers).length > 0);
}

function includesPath(paths: readonly (readonly string[])[] | undefined, path: readonly string[]) {
  return !!paths?.some(
    (parts) => parts.length === path.length && parts.every((part, i) => part === path[i]),
  );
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
 * `pathKey`, `subscribe`) wrapping an `@rspc/client` client.
 *
 * Plain RPC apps pay only for lightweight option builders and ordinary path/input
 * invalidation. For causal freshness, ETags, single-flight refreshes, or live
 * `/_changes` feeds, inject `freshness()` from `@rspc/tanstack-query/freshness`.
 */
export function createTanstackQueryUtils<P extends Procedures, B = unknown>(
  client: Client<P, B>,
  options?: CreateTanstackQueryUtilsOptions,
): TanstackQueryUtils<P, B> {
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
    runtime.freshness?.queries.find(
      (q) => q.path.length === path.length && q.path.every((part, i) => part === path[i]),
    );
  const baseKey = [...(options?.baseKey ?? DEFAULT_BASE_KEY)];

  function prepareRead(
    path: readonly string[],
    kind: "query" | "infinite" | "streamed",
    opts: BuilderOptions,
    requireInfinitePager = false,
  ) {
    const {
      input,
      context: providers,
      rspc,
      singleFlight,
      pagerKey,
      reducerKey,
      cursor: _cursorCodec,
      ...rest
    } = opts;
    if (
      kind === "streamed" &&
      rest.reducer !== undefined &&
      (typeof reducerKey !== "string" || !reducerKey.trim())
    ) {
      throw new TypeError("Custom streamed query reducers require a nonempty reducerKey");
    }
    const context = providers && { ...providers };
    const ids = extractContextIds(context);
    const call = {
      context,
      method: rspc?.method,
      headers: copyHeaders(rspc?.headers),
    };

    const cursorDesc = kind === "infinite" ? runtime.cursorOf(path) : undefined;
    const isExactInfinite =
      kind === "infinite" &&
      (requireInfinitePager ||
        typeof input === "function" ||
        "initialPageParam" in opts ||
        cursorDesc !== undefined);

    const normalized = isExactInfinite
      ? normalizeInfinite(path, cursorDesc, opts, requireInfinitePager)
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
        ? buildInfiniteQueryKey(baseKey, path, request.input, false, ids, page)
        : kind === "streamed"
          ? buildStreamedQueryKey(
              baseKey,
              path,
              request.input,
              false,
              ids,
              rest.reducer === undefined ? undefined : reducerKey,
            )
          : buildQueryKey(baseKey, path, request.input, false, ids);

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
      inputFor,
      rest,
      refresh,
      initial,
      freshnessMeta,
    };
  }

  function mutationKey(path: readonly string[], headers?: RspcCallOptions["headers"]) {
    const ids = extractContextIds(runtime.resolveContext(path, undefined, true));
    const key = buildMutationKey(baseKey, path, ids);
    mutationOwners.set(mutationMarker(key), {
      runtime,
      headers,
      operation: hashKey([baseKey, path]),
      keyHash: hashKey(key),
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
    const raw = (arg ?? {}) as BuilderOptions;
    const opts =
      isSkipToken(arg) ||
      method === "pathKey" ||
      method === "pathFilter" ||
      method === "mutationKey" ||
      method === "mutationOptions"
        ? raw
        : { ...raw, context: runtime.resolveContext(path, raw.context) };
    switch (method) {
      case "pathKey":
        return buildPathKey(baseKey, path);

      case "pathFilter":
        return { ...opts, queryKey: buildPathKey(baseKey, path) };

      case "queryFilter": {
        const { queryKey, rest } = prepareRead(path, "query", opts);
        return { ...rest, queryKey };
      }

      case "infiniteQueryFilter": {
        const { input, context: providers, rspc: _r, singleFlight: _sf, ...rest } = opts;
        const ids = extractContextIds(providers && { ...providers });
        const encoded =
          input !== undefined ? snapshotInput(runtime.encodeInput(path, input)) : undefined;
        return { ...rest, queryKey: buildInfiniteQueryKey(baseKey, path, encoded, false, ids) };
      }

      case "queryKey":
        return prepareRead(path, "query", opts).queryKey;
      case "infiniteQueryKey":
        return prepareRead(path, "infinite", opts, false).queryKey;
      case "streamedQueryKey":
        return prepareRead(path, "streamed", opts).queryKey;

      case "subscriptionKey":
        return buildSubscriptionKey(
          baseKey,
          path,
          runtime.encodeInput(path, opts.input),
          extractContextIds(opts.context),
        );

      case "queryOptions":
      case "infiniteQueryOptions": {
        const infinite = method === "infiniteQueryOptions";
        const buildKey = infinite ? buildInfiniteQueryKey : buildQueryKey;
        if (isSkipToken(arg)) {
          const queryKey = buildKey(baseKey, path, undefined, true);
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
        const { queryKey, request, call, inputFor, rest, refresh, initial, freshnessMeta } =
          prepareRead(path, infinite ? "infinite" : "query", opts, infinite);
        const queryFn = engine
          ? async ({ client: qClient, signal, pageParam, queryKey: own }: QueryFunctionContext) => {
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
                return await runtime.query(request.path, inputFor(pageParam), { ...call, signal });
              } catch (cause) {
                adapterError(cause, signal);
              }
            };
        if (refresh && engine)
          engine.markQuery(queryFn, {
            runtime,
            queryHash: hashKey(queryKey),
            context: call.context,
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
        const { rspc, context: _ignoredContext, singleFlight, refresh, ...rest } = opts;
        const asks = refresh ? Array.from(refresh as readonly RefreshRequest[]) : [];
        const headers = rspc?.headers;
        const rspcOpts = {
          method: rspc?.method,
          headers: copyHeaders(headers),
        };
        const mode =
          singleFlight !== false &&
          includesPath(manifest?.mutations, path) &&
          !hasOverrides(rspcOpts)
            ? limits
            : includesPath(runtime.singleFlight?.nonInvalidatingMutations, path)
              ? "nonInvalidating"
              : "invalidate";
        if (asks.length) {
          if (!engine) throw new TypeError("refresh needs freshness({ singleFlight })");
          engine.validateRefresh(runtime, manifest?.queries, mode, path, asks);
        }
        const key = mutationKey(path, headers);
        const issued = mutationOwners.get(mutationMarker(key));
        const mutationFn = async (variables?: CallFields, mutation?: MutationFunctionContext) => {
          const owner =
            mutation?.mutationKey && mutationOwners.get(mutationMarker(mutation.mutationKey));
          if (mutation && !sameOwner(owner, issued)) {
            throw new RspcTransportError(
              "Cannot resume a mutation without its original rspc client, operation and headers",
            );
          }
          const mutationId = (mutation as { mutationId?: unknown } | undefined)?.mutationId;
          if (asks.length && mutation && typeof mutationId !== "number") {
            engine!.validateRefresh();
          }
          try {
            const input = variables?.input;
            const context = runtime.resolveContext(path, variables?.context);
            const call = { ...rspcOpts, context };
            if (!mutation) return (await runtime.mutation(path, input, call)).data;
            if (engine) {
              return await engine.executeMutation({
                runtime,
                client: mutation.client,
                baseKey,
                mode,
                path,
                input,
                call,
                refresh: asks,
                overrides: variables?.context,
                mutationId: typeof mutationId === "number" ? mutationId : undefined,
              });
            }
            return await executePlainMutation(
              runtime,
              mutation.client,
              baseKey,
              path,
              input,
              call,
              mode !== "nonInvalidating",
            );
          } catch (cause) {
            adapterError(cause);
          }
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
        } = prepareRead(path, "streamed", opts);
        const { refetchMode, reducer, initialValue, ...rest } = streamOptions;
        const streamFn = ({ signal }: QueryFunctionContext) =>
          runtime.iterate(request.path, request.input, { ...call, signal });
        const params = { streamFn, refetchMode };
        const queryFn = reducer
          ? experimental_streamedQuery({ ...params, reducer, initialValue })
          : experimental_streamedQuery(params);
        return { ...rest, queryKey, queryFn };
      }

      case "subscribe": {
        if (isSkipToken(arg)) {
          return { unsubscribe() {} };
        }
        const { input, ...subOpts } = opts;
        const proc = traverseClient(client, path) as SubscriptionMethod;
        return proc.subscribe(input, subOpts);
      }
    }
  }

  return createProxy([]) as TanstackQueryUtils<P, B>;
}

type MutationFamily = Record<
  string,
  { mutationKey(): readonly unknown[]; readonly "~types": { input: unknown } }
>;
type PendingInput<P extends MutationFamily[string]> = P["~types"]["input"];

/** Discriminated pending mutation intent returned by `useMutationState(pending(family))`. */
export type Pending<T extends MutationFamily> = {
  [K in keyof T & string]: {
    readonly kind: K;
    readonly input: PendingInput<T[K]> | (null extends PendingInput<T[K]> ? undefined : never);
    readonly seq: number;
    readonly paused: boolean;
  };
}[keyof T & string];

const mutationVars = (m: Mutation) => m.state.variables as CallFields | undefined;

/**
 * Typed options for TanStack Query's `useMutationState` selecting pending inputs of the given
 * rspc mutation procedures. Intents match by value of `(baseKey, path, contextIds)` across
 * recreated client views while validating rspc-issued option ownership. Writes with per-call
 * `context` overrides are absent from the key and skipped.
 */
export function pending<const T extends MutationFamily>(family: T) {
  const ops = new Map(Object.entries(family).map(([kind, p]) => [hashKey(p.mutationKey()), kind]));
  if (ops.size !== Object.keys(family).length) {
    throw new TypeError("pending() expects each mutation procedure once");
  }

  function kindOf(m: Mutation) {
    const { mutationKey, mutationFn } = m.options;
    if (!mutationKey || !mutationFn || mutationVars(m)?.context !== undefined) return;
    const owner = mutationOwners.get(mutationMarker(mutationKey));
    if (!sameOwner(owner, mutationOwners.get(mutationFn))) return;
    try {
      const keyHash = hashKey(mutationKey);
      if (keyHash === owner!.keyHash) return ops.get(keyHash);
    } catch {
      return;
    }
  }

  return {
    filters: { status: "pending" as const, predicate: (m: Mutation) => kindOf(m) !== undefined },
    select: (m: Mutation) =>
      ({
        kind: kindOf(m),
        input: mutationVars(m)?.input,
        seq: m.mutationId,
        paused: m.state.isPaused,
      }) as Pending<T>,
  };
}
