import { type Client, type Procedures, traverseClient } from "@rspc/client";
import {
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
	buildSubscriptionKey,
} from "./keys";
import type {
	CreateTanstackQueryUtilsOptions,
	RspcCallOptions,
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
	"subscribe",
]);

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
