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
	type MutationFunctionContext,
	type QueryFunctionContext,
} from "@tanstack/query-core";
import { executeMutation, markQuery } from "./invalidation";
import {
	buildInfiniteQueryKey,
	buildMutationKey,
	buildPathKey,
	buildQueryKey,
	buildStreamedQueryKey,
	buildSubscriptionKey,
} from "./keys";
import { subscriptionToAsyncIterable } from "./stream";
import { isSkipToken, UTILS_CLIENT } from "./subscription";
import type {
	CreateTanstackQueryUtilsOptions,
	RspcCallOptions,
	StreamedQueryRefetchMode,
	TanstackQueryUtils,
} from "./types";

export * from "./keys";
export * from "./types";

const DEFAULT_BASE_KEY: readonly unknown[] = ["rspc"];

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
	context?: Record<string, ContextHeaderValue<string> | null> | undefined;
};

type BuilderOptions = CallFields & {
	rspc?: RspcCallOptions | undefined;
	refetchMode?: StreamedQueryRefetchMode | undefined;
	reducerKey?: string;
	reducer?: ((acc: unknown, chunk: unknown) => unknown) | undefined;
	initialValue?: unknown;
	[key: string]: unknown;
};

type QueryMethod = {
	query: (input: unknown, callOpts?: unknown) => Promise<unknown>;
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
	{ runtime: ClientRuntime; headers: RspcCallOptions["headers"] }
>();

// Empty options and empty header collections do not change the request.
function hasOverrides(opts?: RspcCallOptions) {
	if (opts?.method !== undefined) return true;
	const headers = opts?.headers;
	if (!headers) return false;
	if (Array.isArray(headers)) return headers.length > 0;
	if (typeof headers.forEach === "function") {
		let present = false;
		headers.forEach(() => {
			present = true;
		});
		return present;
	}
	return Object.keys(headers).length > 0;
}

/**
 * Create framework-agnostic TanStack Query v5 option builders (`queryOptions`,
 * `infiniteQueryOptions`, `mutationOptions`, `streamedQueryOptions`, `queryKey`,
 * `pathKey`, `subscribe`) wrapping an `@rspc/client` client.
 *
 * Works with `@tanstack/react-query`, `@tanstack/solid-query`, `@tanstack/vue-query`,
 * `@tanstack/svelte-query`, and standalone `QueryClient` during SSR / RSC.
 */
export function createTanstackQueryUtils<P extends Procedures>(
	client: Client<P>,
	options?: CreateTanstackQueryUtilsOptions,
): TanstackQueryUtils<P> {
	const runtime = clientRuntime(client);
	const policy = options?.singleFlight;
	const { maxReads, maxCandidates, timeoutMs } =
		typeof policy === "object" ? policy : {};
	const limits = { maxReads, maxCandidates, timeoutMs };
	const enabled =
		policy === true ||
		maxReads !== undefined ||
		maxCandidates !== undefined ||
		timeoutMs !== undefined;
	const manifest =
		enabled && singleFlightEnabled(limits) ? runtime.singleFlight : undefined;
	const includes = (
		paths: readonly (readonly string[])[] | undefined,
		path: readonly string[],
	) =>
		!!paths?.some(
			(parts) =>
				parts.length === path.length &&
				parts.every((part, i) => part === path[i]),
		);
	const baseKey = [...(options?.baseKey ?? DEFAULT_BASE_KEY)];

	function readKey(
		path: readonly string[],
		opts: BuilderOptions,
		infinite = false,
	) {
		const { input, context, initialPageParam } = opts;
		const ids = extractContextIds(context);
		if (!infinite) return buildQueryKey(baseKey, path, input, false, ids);
		if (!("initialPageParam" in opts))
			return buildInfiniteQueryKey(baseKey, path, input, false, ids);
		const build = input as (page: unknown) => unknown;
		return buildInfiniteQueryKey(
			baseKey,
			path,
			build(initialPageParam),
			false,
			ids,
			{ initialPageParam },
		);
	}

	function mutationKey(
		path: readonly string[],
		headers?: RspcCallOptions["headers"],
	) {
		const key = buildMutationKey(baseKey, path);
		mutationOwners.set(mutationMarker(key), { runtime, headers });
		return key;
	}

	function createProxy(path: readonly string[]): unknown {
		// Fresh target per proxy avoids shared module-level mutable state.
		const target = () => {};

		return new Proxy(target, {
			get(_, key) {
				if (typeof key !== "string") {
					if (key === Symbol.toStringTag) return "rspcTanstackQueryUtils";
					if (key === UTILS_CLIENT) return client;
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
					throw new Error(
						`Invalid @rspc/tanstack-query call at path "${path.join(".")}"`,
					);
				}
				const procPath = path.slice(0, -1);
				return dispatch(procPath, method as MethodName, args[0]);
			},
		});
	}

	function dispatch(
		path: readonly string[],
		method: MethodName,
		arg: unknown,
	): unknown {
		const opts = (arg ?? {}) as BuilderOptions;
		switch (method) {
			case "pathKey":
				return buildPathKey(baseKey, path);

			case "pathFilter":
				return { ...opts, queryKey: buildPathKey(baseKey, path) };

			case "queryFilter": {
				const { input, context, ...filters } = opts;
				return { ...filters, queryKey: readKey(path, { input, context }) };
			}

			case "queryKey":
			case "infiniteQueryKey":
				return readKey(path, opts, method === "infiniteQueryKey");

			case "streamedQueryKey":
				return buildStreamedQueryKey(
					baseKey,
					path,
					opts.input,
					false,
					extractContextIds(opts.context),
				);

			case "subscriptionKey":
				return buildSubscriptionKey(
					baseKey,
					path,
					opts.input,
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
					throw new Error(
						`infiniteQueryOptions at "${path.join(".")}" requires an options object`,
					);
				}
				const { input, rspc, context, singleFlight, ...rest } = opts;
				const buildInput = input as (pageParam: unknown) => unknown;
				const queryKey = readKey(path, opts, infinite);
				const queryFn = (ctx: QueryFunctionContext) => {
					const proc = traverseClient(client, path) as QueryMethod;
					return proc
						.query(infinite ? buildInput(ctx.pageParam) : input, {
							...rspc,
							context,
							signal: ctx.signal,
						})
						.catch((cause) => adapterError(cause, ctx.signal));
				};
				if (
					!infinite &&
					singleFlight !== false &&
					includes(manifest?.queries, path) &&
					!hasOverrides(rspc)
				) {
					markQuery(queryFn, { runtime, key: queryKey, context, path });
				}
				return { ...rest, queryKey, queryFn };
			}

			case "mutationKey":
				return mutationKey(path);

			case "mutationOptions": {
				const {
					rspc: rspcOpts,
					context: _ignoredContext,
					singleFlight,
					...rest
				} = opts;
				const mode =
					singleFlight !== false &&
					includes(manifest?.mutations, path) &&
					!hasOverrides(rspcOpts)
						? limits
						: includes(runtime.singleFlight?.nonInvalidatingMutations, path)
							? "nonInvalidating"
							: "invalidate";
				return {
					...rest,
					mutationKey: mutationKey(path, rspcOpts?.headers),
					mutationFn: (
						variables?: CallFields,
						mutation?: MutationFunctionContext,
					) => {
						const owner =
							mutation?.mutationKey &&
							mutationOwners.get(mutationMarker(mutation.mutationKey));
						if (
							mutation &&
							(owner?.runtime !== runtime ||
								owner.headers !== rspcOpts?.headers)
						) {
							return Promise.reject(
								new RspcTransportError(
									"Cannot resume a mutation without its original rspc client and headers",
								),
							);
						}
						const { input, context } = variables ?? {};
						const call =
							context !== undefined ? { ...rspcOpts, context } : rspcOpts;
						if (!mutation)
							return runtime
								.mutation(path, input, call)
								.then((result) => result.data)
								.catch(adapterError);
						return executeMutation(
							runtime,
							mutation.client,
							baseKey,
							mode,
							path,
							input,
							call,
						).catch(adapterError);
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
					input,
					rspc: rspcOpts,
					context,
					refetchMode,
					reducer,
					reducerKey,
					initialValue,
					...rest
				} = opts;
				if (
					reducer !== undefined &&
					(typeof reducerKey !== "string" || !reducerKey.trim())
				) {
					throw new TypeError(
						"Custom streamed query reducers require a nonempty reducerKey",
					);
				}
				const contextIds = extractContextIds(context);
				const queryKey = buildStreamedQueryKey(
					baseKey,
					path,
					input,
					false,
					contextIds,
					reducer === undefined ? undefined : reducerKey,
				);

				const streamFn = (ctx: QueryFunctionContext) => {
					const signal = ctx.signal;
					const proc = traverseClient(client, path) as SubscriptionMethod;
					return subscriptionToAsyncIterable(
						(handlers) =>
							proc.subscribe(input, {
								...rspcOpts,
								context,
								...handlers,
								signal,
							}),
						signal,
					);
				};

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

	return createProxy([]) as TanstackQueryUtils<P>;
}
