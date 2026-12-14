import {
	type Client,
	type ContextHeaderValue,
	clientRuntime,
	extractContextIds,
	type Procedures,
	singleFlightEnabled,
	traverseClient,
} from "@rspc/client";
import {
	experimental_streamedQuery,
	type MutationFunctionContext,
	type QueryFilters,
	type QueryFunctionContext,
	type SkipToken,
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

function subscriptionToAsyncIterable<T>(
	start: (handlers: {
		onData: (value: T) => void;
		onError: (err: unknown) => void;
		onComplete: () => void;
	}) => { unsubscribe: () => void },
	signal: AbortSignal | undefined,
): AsyncIterable<T> {
	return {
		[Symbol.asyncIterator](): AsyncIterator<T> {
			const queue: T[] = [];
			let waiter: {
				resolve: (result: IteratorResult<T>) => void;
				reject: (reason: unknown) => void;
			} | null = null;
			let completed = false;
			let hasError = false;
			let errorValue: unknown;
			let closed = false;

			const takeWaiter = () => {
				const pending = waiter;
				waiter = null;
				return pending;
			};

			const cleanup = () => {
				if (closed) return;
				closed = true;
				completed = true;
				signal?.removeEventListener("abort", cleanup);
				sub.unsubscribe();
				takeWaiter()?.resolve({ value: undefined as never, done: true });
			};

			const sub = start({
				onData(value) {
					if (completed || hasError) return;
					const pending = takeWaiter();
					if (pending) pending.resolve({ value, done: false });
					else queue.push(value);
				},
				onError(err) {
					if (completed || hasError) return;
					hasError = true;
					errorValue = err;
					signal?.removeEventListener("abort", cleanup);
					takeWaiter()?.reject(err);
				},
				onComplete() {
					if (completed || hasError) return;
					completed = true;
					signal?.removeEventListener("abort", cleanup);
					takeWaiter()?.resolve({ value: undefined as never, done: true });
				},
			});

			if (signal) {
				if (signal.aborted) {
					cleanup();
				} else {
					signal.addEventListener("abort", cleanup, { once: true });
				}
			}

			return {
				next(): Promise<IteratorResult<T>> {
					if (queue.length > 0) {
						const value = queue.shift() as T;
						return Promise.resolve({ value, done: false });
					}
					if (hasError) {
						const err = errorValue;
						hasError = false;
						completed = true;
						return Promise.reject(err);
					}
					if (completed) {
						return Promise.resolve({ value: undefined as never, done: true });
					}
					return new Promise<IteratorResult<T>>((resolve, reject) => {
						waiter = { resolve, reject };
					});
				},
				return(): Promise<IteratorResult<T>> {
					cleanup();
					return Promise.resolve({ value: undefined as never, done: true });
				},
			};
		},
	};
}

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
	const baseKey =
		options?.baseKey !== undefined
			? [...options.baseKey]
			: [...DEFAULT_BASE_KEY];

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
		switch (method) {
			case "pathKey":
				return buildPathKey(baseKey, path);

			case "pathFilter": {
				const filters = arg as Omit<QueryFilters, "queryKey"> | undefined;
				return {
					...filters,
					queryKey: buildPathKey(baseKey, path),
				};
			}

			case "queryFilter": {
				const rawOpts = arg as
					| (CallFields & Omit<QueryFilters, "queryKey">)
					| undefined;
				const { input, context, ...filters } = rawOpts ?? {};
				const contextIds = extractContextIds(context);
				return {
					...filters,
					queryKey: buildQueryKey(baseKey, path, input, false, contextIds),
				};
			}

			case "queryKey": {
				const opts = arg as CallFields | undefined;
				const ids = extractContextIds(opts?.context);
				return buildQueryKey(baseKey, path, opts?.input, false, ids);
			}

			case "infiniteQueryKey": {
				const opts = arg as CallFields | undefined;
				const ids = extractContextIds(opts?.context);
				return buildInfiniteQueryKey(baseKey, path, opts?.input, false, ids);
			}

			case "streamedQueryKey": {
				const opts = arg as CallFields | undefined;
				const ids = extractContextIds(opts?.context);
				return buildStreamedQueryKey(baseKey, path, opts?.input, false, ids);
			}

			case "subscriptionKey": {
				const opts = arg as CallFields | undefined;
				const ids = extractContextIds(opts?.context);
				return buildSubscriptionKey(baseKey, path, opts?.input, ids);
			}

			case "queryOptions":
			case "infiniteQueryOptions": {
				const opts = arg as BuilderOptions | SkipToken | undefined;
				const infinite = method === "infiniteQueryOptions";
				const buildKey = infinite ? buildInfiniteQueryKey : buildQueryKey;
				if (isSkipToken(opts)) {
					const queryKey = buildKey(baseKey, path, undefined, true);
					return infinite
						? {
								queryKey,
								queryFn: opts,
								initialPageParam: undefined,
								getNextPageParam: () => undefined,
							}
						: { queryKey, queryFn: opts };
				}
				if (infinite && (!opts || typeof opts !== "object")) {
					throw new Error(
						`infiniteQueryOptions at "${path.join(".")}" requires an options object`,
					);
				}
				const { input, rspc, context, singleFlight, ...rest } = opts ?? {};
				const buildInput = input as (pageParam: unknown) => unknown;
				const initialInput = infinite
					? buildInput(rest.initialPageParam)
					: input;
				const ids = extractContextIds(context);
				const queryKey = buildKey(baseKey, path, initialInput, false, ids);
				const queryFn = (ctx: QueryFunctionContext) => {
					const proc = traverseClient(client, path) as QueryMethod;
					return proc.query(
						infinite ? buildInput(ctx.pageParam) : input,
						context !== undefined
							? { ...rspc, context, signal: ctx.signal }
							: { ...rspc, signal: ctx.signal },
					);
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
				return buildMutationKey(baseKey, path);

			case "mutationOptions": {
				const opts = arg as BuilderOptions | undefined;
				const {
					rspc: rspcOpts,
					context: _ignoredContext,
					singleFlight,
					...rest
				} = opts ?? {};
				const offer =
					singleFlight !== false &&
					includes(manifest?.mutations, path) &&
					!hasOverrides(rspcOpts);
				const nonInvalidating = includes(
					runtime.singleFlight?.nonInvalidatingMutations,
					path,
				);
				return {
					...rest,
					mutationKey: buildMutationKey(baseKey, path),
					mutationFn: (
						variables?: CallFields,
						mutation?: MutationFunctionContext,
					) => {
						const input = variables?.input;
						const context = variables?.context;
						const callOpts =
							context !== undefined ? { ...rspcOpts, context } : rspcOpts;
						if (!mutation)
							return runtime
								.mutation(path, input, callOpts)
								.then((result) => result.data);
						return executeMutation(
							runtime,
							mutation.client,
							baseKey,
							context,
							offer
								? limits
								: nonInvalidating
									? "nonInvalidating"
									: "invalidate",
							(refresh) =>
								runtime.mutation(
									path,
									input,
									refresh.length
										? { ...callOpts, ...limits, refresh }
										: callOpts,
								),
						);
					},
				};
			}

			case "streamedQueryOptions": {
				const opts = arg as BuilderOptions | SkipToken | undefined;
				if (isSkipToken(opts)) {
					return {
						queryKey: buildStreamedQueryKey(baseKey, path, undefined, true),
						queryFn: opts,
					};
				}
				const {
					input,
					rspc: rspcOpts,
					context,
					refetchMode,
					reducer,
					initialValue,
					...rest
				} = opts ?? {};
				const contextIds = extractContextIds(context);
				const queryKey = buildStreamedQueryKey(
					baseKey,
					path,
					input,
					false,
					contextIds,
				);

				const streamFn = (ctx: QueryFunctionContext) => {
					const signal = ctx.signal;
					const proc = traverseClient(client, path) as SubscriptionMethod;
					return subscriptionToAsyncIterable(
						(handlers) =>
							proc.subscribe(
								input,
								context !== undefined
									? { ...rspcOpts, context, ...handlers, signal }
									: { ...rspcOpts, ...handlers, signal },
							),
						signal,
					);
				};

				const streamedParams: Record<string, unknown> = { streamFn };
				if (refetchMode !== undefined) {
					streamedParams.refetchMode = refetchMode;
				}
				if (reducer !== undefined) {
					streamedParams.reducer = reducer;
					streamedParams.initialValue = initialValue;
				}

				return {
					...rest,
					queryKey,
					queryFn: experimental_streamedQuery(streamedParams as any),
				};
			}

			case "subscribe": {
				const opts = arg as BuilderOptions | SkipToken | undefined;
				if (isSkipToken(opts)) {
					return { unsubscribe() {} };
				}
				const { input, ...subOpts } = opts ?? {};
				const proc = traverseClient(client, path) as SubscriptionMethod;
				return proc.subscribe(input, subOpts);
			}
		}
	}

	return createProxy([]) as TanstackQueryUtils<P>;
}
