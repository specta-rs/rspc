import {
	type Client,
	type ContextHeaderValue,
	extractContextIds,
	type Procedures,
	traverseClient,
} from "@rspc/client";
import {
	experimental_streamedQuery,
	type QueryFilters,
	type QueryFunctionContext,
	type SkipToken,
	skipToken,
} from "@tanstack/query-core";
import {
	buildInfiniteQueryKey,
	buildMutationKey,
	buildPathKey,
	buildQueryKey,
	buildStreamedQueryKey,
	buildSubscriptionKey,
} from "./keys";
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

			const cleanup = () => {
				if (closed) return;
				closed = true;
				completed = true;
				signal?.removeEventListener("abort", cleanup);
				sub.unsubscribe();
				if (waiter) {
					const pending = waiter;
					waiter = null;
					pending.resolve({ value: undefined as never, done: true });
				}
			};

			const sub = start({
				onData(value) {
					if (closed || completed || hasError) return;
					if (waiter) {
						const pending = waiter;
						waiter = null;
						pending.resolve({ value, done: false });
					} else {
						queue.push(value);
					}
				},
				onError(err) {
					if (closed || completed || hasError) return;
					hasError = true;
					errorValue = err;
					signal?.removeEventListener("abort", cleanup);
					if (waiter) {
						const pending = waiter;
						waiter = null;
						pending.reject(err);
					}
				},
				onComplete() {
					if (closed || completed || hasError) return;
					completed = true;
					signal?.removeEventListener("abort", cleanup);
					if (waiter) {
						const pending = waiter;
						waiter = null;
						pending.resolve({ value: undefined as never, done: true });
					}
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
					if (completed || closed) {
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

function isSkipToken(value: unknown): value is SkipToken {
	// Recognise both the local `skipToken` and a `skipToken` symbol imported from
	// another ESM/CJS copy of `@tanstack/query-core`.
	return value === skipToken || typeof value === "symbol";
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
				return dispatch(procPath, method as MethodName, args);
			},
		});
	}

	function dispatch(
		path: readonly string[],
		method: MethodName,
		args: unknown[],
	): unknown {
		switch (method) {
			case "pathKey":
				return buildPathKey(baseKey, path);

			case "pathFilter": {
				const [filters] = args as [Omit<QueryFilters, "queryKey">?];
				return {
					...filters,
					queryKey: buildPathKey(baseKey, path),
				};
			}

			case "queryFilter": {
				const rawOpts = args[0] as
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
				const opts = args[0] as CallFields | undefined;
				const ids = extractContextIds(opts?.context);
				return buildQueryKey(baseKey, path, opts?.input, false, ids);
			}

			case "infiniteQueryKey": {
				const opts = args[0] as CallFields | undefined;
				const ids = extractContextIds(opts?.context);
				return buildInfiniteQueryKey(baseKey, path, opts?.input, false, ids);
			}

			case "streamedQueryKey": {
				const opts = args[0] as CallFields | undefined;
				const ids = extractContextIds(opts?.context);
				return buildStreamedQueryKey(baseKey, path, opts?.input, false, ids);
			}

			case "subscriptionKey": {
				const opts = args[0] as CallFields | undefined;
				const ids = extractContextIds(opts?.context);
				return buildSubscriptionKey(baseKey, path, opts?.input, ids);
			}

			case "queryOptions": {
				const opts = args[0] as BuilderOptions | SkipToken | undefined;
				if (isSkipToken(opts)) {
					return {
						queryKey: buildQueryKey(baseKey, path, undefined, true),
						queryFn: opts,
					};
				}
				const { input, rspc: rspcOpts, context, ...rest } = opts ?? {};
				const contextIds = extractContextIds(context);
				const queryKey = buildQueryKey(baseKey, path, input, false, contextIds);

				return {
					...rest,
					queryKey,
					queryFn: ({ signal }: QueryFunctionContext) => {
						const proc = traverseClient(client, path) as QueryMethod;
						return proc.query(
							input,
							context !== undefined
								? { ...rspcOpts, context, signal }
								: { ...rspcOpts, signal },
						);
					},
				};
			}

			case "infiniteQueryOptions": {
				const opts = args[0] as BuilderOptions | SkipToken | undefined;
				if (isSkipToken(opts)) {
					return {
						queryKey: buildInfiniteQueryKey(baseKey, path, undefined, true),
						queryFn: opts,
						initialPageParam: undefined as never,
						getNextPageParam: () => undefined,
					};
				}
				if (!opts || typeof opts !== "object") {
					throw new Error(
						`infiniteQueryOptions at "${path.join(".")}" requires an options object`,
					);
				}
				const { input: inputOption, rspc: rspcOpts, context, ...rest } = opts;
				const buildInput = inputOption as (pageParam: unknown) => unknown;
				const initialInput = buildInput(rest.initialPageParam);
				const contextIds = extractContextIds(context);
				const queryKey = buildInfiniteQueryKey(
					baseKey,
					path,
					initialInput,
					false,
					contextIds,
				);

				return {
					...rest,
					queryKey,
					queryFn: ({ signal, pageParam }: QueryFunctionContext) => {
						const proc = traverseClient(client, path) as QueryMethod;
						return proc.query(
							buildInput(pageParam),
							context !== undefined
								? { ...rspcOpts, context, signal }
								: { ...rspcOpts, signal },
						);
					},
				};
			}

			case "mutationKey":
				return buildMutationKey(baseKey, path);

			case "mutationOptions": {
				const opts = args[0] as BuilderOptions | undefined;
				const {
					rspc: rspcOpts,
					context: _ignoredContext,
					...rest
				} = opts ?? {};
				return {
					...rest,
					mutationKey: buildMutationKey(baseKey, path),
					mutationFn: (variables?: CallFields) => {
						const proc = traverseClient(client, path) as {
							mutate: (input: unknown, callOpts?: unknown) => Promise<unknown>;
						};
						const input = variables?.input;
						const context = variables?.context;
						return proc.mutate(
							input,
							context !== undefined ? { ...rspcOpts, context } : rspcOpts,
						);
					},
				};
			}

			case "streamedQueryOptions": {
				const opts = args[0] as BuilderOptions | SkipToken | undefined;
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
				const opts = args[0] as BuilderOptions | SkipToken | undefined;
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
