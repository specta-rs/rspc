import {
  type Client,
  type ClientRuntime,
  type ContextHeaderValue,
  clientRuntime,
  extractContextIds,
  isRspcError,
  type Procedures,
  RspcTransportError,
  singleFlightEnabled,
  traverseClient,
} from "@rspc/client";
import {
  experimental_streamedQuery,
  hashKey,
  type MutationFunctionContext,
  type QueryClient,
  type QueryFunctionContext,
} from "@tanstack/query-core";

import {
  type AttachChangeFeedOptions,
  connectRuntimeChangeFeed,
  executeFreshQuery,
  executeMutation,
  markQuery,
} from "./invalidation";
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

export type { AttachChangeFeedOptions } from "./invalidation";
export * from "./keys";
export * from "./types";

const DEFAULT_BASE_KEY: readonly unknown[] = ["rspc"];
const UTILS_BASE_KEY = Symbol.for("@rspc/tanstack-query.baseKey");

function unwrapUtils<P extends Procedures, B = unknown>(
  utils: TanstackQueryUtils<P, B>,
  callerName: string,
) {
  const raw = utils as unknown as {
    [UTILS_CLIENT]?: object;
    [UTILS_BASE_KEY]?: readonly unknown[];
  };
  const root = raw[UTILS_CLIENT];
  if (!root) {
    throw new TypeError(
      `${callerName} expects a utils proxy created by createTanstackQueryUtils()`,
    );
  }
  return {
    runtime: clientRuntime(root),
    baseKey: raw[UTILS_BASE_KEY] ?? DEFAULT_BASE_KEY,
  };
}

/**
 * Attach a scoped live SSE freshness change feed (conventionally `GET {url}/_changes`) to a
 * TanStack `QueryClient`, automatically applying cross-tab/cross-client invalidations,
 * `evict` cache removals, early SSE echo deduplication, and `resync` on server restart/gaps.
 */
export function attachChangeFeed<P extends Procedures, B = unknown>(
  queryClient: QueryClient,
  utils: TanstackQueryUtils<P, B>,
  options?: AttachChangeFeedOptions,
) {
  const { runtime, baseKey } = unwrapUtils(utils, "attachChangeFeed");
  return connectRuntimeChangeFeed(queryClient, runtime, baseKey, options);
}

const METHOD_NAMES = [
  "pathKey",
  "pathFilter",
  "queryKey",
  "queryFilter",
  "infiniteQueryKey",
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
const mutationOwners = new WeakMap<
  object,
  {
    runtime: ClientRuntime;
    operation: string;
    headers: RspcCallOptions["headers"];
  }
>();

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

function createProxyTarget() {
  // Fresh target per proxy avoids shared module-level mutable state.
  return () => {};
}

/**
 * Create framework-agnostic TanStack Query v5 option builders (`queryOptions`,
 * `infiniteQueryOptions`, `mutationOptions`, `streamedQueryOptions`, `queryKey`,
 * `pathKey`, `subscribe`) wrapping an `@rspc/client` client.
 *
 * Works with `@tanstack/react-query`, `@tanstack/solid-query`, `@tanstack/vue-query`,
 * `@tanstack/svelte-query`, and standalone `QueryClient` during SSR / RSC.
 */
export function createTanstackQueryUtils<P extends Procedures, B = unknown>(
  client: Client<P, B>,
  options?: CreateTanstackQueryUtilsOptions,
): TanstackQueryUtils<P, B> {
  const runtime = clientRuntime(client);
  const policy = options?.singleFlight;
  const { maxReads, maxCandidates, timeoutMs, maxInfinitePages } =
    typeof policy === "object" ? policy : {};
  const limits = { maxReads, maxCandidates, timeoutMs, maxInfinitePages };
  const enabled =
    policy === true ||
    maxReads !== undefined ||
    maxCandidates !== undefined ||
    timeoutMs !== undefined ||
    maxInfinitePages !== undefined;
  const manifest = enabled && singleFlightEnabled(limits) ? runtime.singleFlight : undefined;
  const freshnessQueryOf = (path: readonly string[]) =>
    runtime.freshness?.queries.find(
      (q) => q.path.length === path.length && q.path.every((part, i) => part === path[i]),
    );
  const baseKey = [...(options?.baseKey ?? DEFAULT_BASE_KEY)];

  function prepareRead(
    path: readonly string[],
    kind: "query" | "infinite" | "streamed",
    opts: BuilderOptions,
  ) {
    const { input, context: providers, rspc, singleFlight, pagerKey, reducerKey, ...rest } = opts;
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
    // Without a page, infiniteQueryKey is a partial filter on raw input.
    const page =
      kind === "infinite" && "initialPageParam" in rest
        ? {
            initialPageParam: snapshotInput(rest.initialPageParam),
            ...(pagerKey !== undefined && { pagerKey }),
          }
        : undefined;
    const initial = page?.initialPageParam;
    if (page) rest.initialPageParam = initial;
    const build = page ? (input as (param: unknown) => unknown) : undefined;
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
      (kind === "query" || (kind === "infinite" && freshnessMeta?.paginated === true)) &&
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
          if (key === UTILS_BASE_KEY) return baseKey;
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
        if (infinite && (!arg || typeof arg !== "object")) {
          throw new Error(`infiniteQueryOptions at "${path.join(".")}" requires an options object`);
        }
        const { queryKey, request, call, inputFor, rest, refresh, initial, freshnessMeta } =
          prepareRead(path, infinite ? "infinite" : "query", opts);
        const queryFn = async ({ client: qClient, signal, pageParam }: QueryFunctionContext) => {
          try {
            return await executeFreshQuery({
              client: qClient,
              runtime,
              baseKey,
              path: request.path,
              queryKey,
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
        };
        if (refresh)
          markQuery(queryFn, {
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
        const { rspc, context: _ignoredContext, singleFlight, ...rest } = opts;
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
        return {
          ...rest,
          mutationKey: mutationKey(path, headers),
          mutationFn: async (variables?: CallFields, mutation?: MutationFunctionContext) => {
            const owner =
              mutation?.mutationKey && mutationOwners.get(mutationMarker(mutation.mutationKey));
            if (
              mutation &&
              (owner?.runtime !== runtime ||
                owner.operation !== hashKey([baseKey, path]) ||
                owner.headers !== headers)
            ) {
              throw new RspcTransportError(
                "Cannot resume a mutation without its original rspc client, operation and headers",
              );
            }
            try {
              const input = variables?.input;
              const context = runtime.resolveContext(path, variables?.context);
              const call = context || rspcOpts ? { ...rspcOpts, context } : undefined;
              if (!mutation) return (await runtime.mutation(path, input, call)).data;
              return await executeMutation(
                runtime,
                mutation.client,
                baseKey,
                mode,
                path,
                input,
                call,
              );
            } catch (cause) {
              adapterError(cause);
            }
          },
        };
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
