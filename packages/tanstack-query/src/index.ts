import { type Client, type Procedures, traverseClient } from "@rspc/client";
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

type MethodName =
	| "pathKey"
	| "pathFilter"
	| "queryKey"
	| "queryFilter"
	| "infiniteQueryKey"
	| "queryOptions"
	| "infiniteQueryOptions"
	| "mutationKey"
	| "mutationOptions"
	| "subscriptionKey"
	| "streamedQueryKey"
	| "streamedQueryOptions"
	| "subscribe";

const UTIL_METHODS = new Set<string>([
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
]);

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
				signal?.removeEventListener("abort", onAbort);
				sub.unsubscribe();
				if (waiter) {
					const pending = waiter;
					waiter = null;
					pending.resolve({ value: undefined as never, done: true });
				}
			};

			const onAbort = () => {
				cleanup();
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
					signal?.removeEventListener("abort", onAbort);
					if (waiter) {
						const pending = waiter;
						waiter = null;
						pending.reject(err);
					}
				},
				onComplete() {
					if (closed || completed || hasError) return;
					completed = true;
					signal?.removeEventListener("abort", onAbort);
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
					signal.addEventListener("abort", onAbort, { once: true });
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

function stripRspcOption<T extends { rspc?: RspcCallOptions | undefined }>(
	opts: T | undefined,
): { rspcOpts: RspcCallOptions | undefined; rest: Omit<T, "rspc"> } {
	if (!opts) {
		return { rspcOpts: undefined, rest: {} as Omit<T, "rspc"> };
	}
	const { rspc, ...rest } = opts;
	return { rspcOpts: rspc, rest: rest as Omit<T, "rspc"> };
}

/**
 * Create framework-agnostic TanStack Query v5 option builders (`queryOptions`,
 * `infiniteQueryOptions`, `mutationOptions`, `queryKey`, `pathKey`, `subscribe`)
 * wrapping an `@rspc/client` client.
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

			case "queryKey": {
				const [input] = args;
				return buildQueryKey(baseKey, path, input);
			}

			case "queryFilter": {
				const [input, filters] = args as [
					unknown,
					Omit<QueryFilters, "queryKey">?,
				];
				return {
					...filters,
					queryKey: buildQueryKey(baseKey, path, input),
				};
			}

			case "infiniteQueryKey": {
				const [input] = args;
				return buildInfiniteQueryKey(baseKey, path, input);
			}

			case "queryOptions": {
				const [input, opts] = args as [unknown, Record<string, any>?];
				const isSkipped = isSkipToken(input);
				const { rspcOpts, rest } = stripRspcOption(opts);
				const queryKey = buildQueryKey(
					baseKey,
					path,
					isSkipped ? undefined : input,
					isSkipped,
				);

				if (isSkipped) {
					return {
						...rest,
						queryKey,
						queryFn: input,
					};
				}

				return {
					...rest,
					queryKey,
					queryFn: ({ signal }: QueryFunctionContext) => {
						const proc = traverseClient(client, path) as {
							query: (input: unknown, callOpts?: unknown) => Promise<unknown>;
						};
						return proc.query(input, { ...rspcOpts, signal });
					},
				};
			}

			case "infiniteQueryOptions": {
				const [opts] = args as [Record<string, any>?];
				if (!opts || typeof opts !== "object") {
					throw new Error(
						`infiniteQueryOptions at "${path.join(".")}" requires an options object`,
					);
				}
				const { input: inputOption, rspc: rspcOpts, ...rest } = opts;
				const isSkipped = isSkipToken(inputOption);
				const initialInput = isSkipped
					? undefined
					: (inputOption as (pageParam: unknown) => unknown)(
							rest.initialPageParam,
						);
				const queryKey = buildInfiniteQueryKey(
					baseKey,
					path,
					initialInput,
					isSkipped,
				);

				if (isSkipped) {
					return {
						...rest,
						queryKey,
						queryFn: inputOption,
					};
				}

				const buildInput = inputOption as (pageParam: unknown) => unknown;
				return {
					...rest,
					queryKey,
					queryFn: ({ signal, pageParam }: QueryFunctionContext) => {
						const proc = traverseClient(client, path) as {
							query: (input: unknown, callOpts?: unknown) => Promise<unknown>;
						};
						return proc.query(buildInput(pageParam), {
							...rspcOpts,
							signal,
						});
					},
				};
			}

			case "mutationKey":
				return buildMutationKey(baseKey, path);

			case "mutationOptions": {
				const [opts] = args as [Record<string, any>?];
				const { rspcOpts, rest } = stripRspcOption(opts);
				return {
					...rest,
					mutationKey: buildMutationKey(baseKey, path),
					mutationFn: (variables: unknown) => {
						const proc = traverseClient(client, path) as {
							mutate: (input: unknown, callOpts?: unknown) => Promise<unknown>;
						};
						return proc.mutate(variables, rspcOpts);
					},
				};
			}

			case "subscriptionKey": {
				const [input] = args;
				return buildSubscriptionKey(baseKey, path, input);
			}

			case "streamedQueryKey": {
				const [input] = args;
				return buildStreamedQueryKey(baseKey, path, input);
			}

			case "streamedQueryOptions": {
				const [input, opts] = args as [unknown, Record<string, any>?];
				const isSkipped = isSkipToken(input);
				const {
					rspc: rspcOpts,
					refetchMode,
					reducer,
					initialValue,
					...rest
				} = (opts ?? {}) as {
					rspc?: RspcCallOptions | undefined;
					refetchMode?: StreamedQueryRefetchMode | undefined;
					reducer?: ((acc: unknown, chunk: unknown) => unknown) | undefined;
					initialValue?: unknown;
					[key: string]: unknown;
				};
				const queryKey = buildStreamedQueryKey(
					baseKey,
					path,
					isSkipped ? undefined : input,
					isSkipped,
				);

				if (isSkipped) {
					return {
						...rest,
						queryKey,
						queryFn: input,
					};
				}

				const streamFn = (ctx: QueryFunctionContext) => {
					const signal = ctx.signal;
					const proc = traverseClient(client, path) as {
						subscribe: (
							input: unknown,
							subOpts?: Record<string, unknown>,
						) => { unsubscribe: () => void };
					};
					return subscriptionToAsyncIterable(
						(handlers) =>
							proc.subscribe(input, {
								...rspcOpts,
								...handlers,
								signal,
							}),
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
				const [input, opts] = args as [unknown, Record<string, any>?];
				if (isSkipToken(input)) {
					return { unsubscribe() {} };
				}
				const proc = traverseClient(client, path) as {
					subscribe: (
						input: unknown,
						subOpts?: unknown,
					) => { unsubscribe: () => void };
				};
				return proc.subscribe(input, opts);
			}
		}
	}

	return createProxy([]) as TanstackQueryUtils<P>;
}
