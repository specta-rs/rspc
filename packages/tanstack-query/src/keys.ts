import type { DataTag, InfiniteData } from "@tanstack/query-core";

export type RspcPathKey = readonly unknown[];

export type RspcQueryKey = readonly unknown[];

export type RspcInfiniteQueryKey = readonly unknown[];

export type RspcMutationKey = readonly unknown[];

export type RspcSubscriptionKey = readonly unknown[];

export type RspcStreamedQueryKey = readonly unknown[];

export type TaggedQueryKey<TOutput, TError> = DataTag<
	RspcQueryKey,
	TOutput,
	TError
>;

export type TaggedInfiniteQueryKey<TOutput, TPageParam, TError> = DataTag<
	RspcInfiniteQueryKey,
	InfiniteData<TOutput, TPageParam>,
	TError
>;

export type TaggedStreamedQueryKey<TData, TError> = DataTag<
	RspcStreamedQueryKey,
	TData,
	TError
>;

export function buildPathKey(
	baseKey: readonly unknown[],
	path: readonly string[],
): RspcPathKey {
	return [...baseKey, ...path];
}

export function buildQueryKey<TOutput, TError>(
	baseKey: readonly unknown[],
	path: readonly string[],
	input?: unknown,
	skipped?: boolean,
): TaggedQueryKey<TOutput, TError> {
	const meta = skipped
		? ({ type: "query", skipped: true } as const)
		: input === undefined || input === null
			? ({ type: "query" } as const)
			: ({ type: "query", input } as const);
	return [...baseKey, ...path, meta] as unknown as TaggedQueryKey<
		TOutput,
		TError
	>;
}

export function buildInfiniteQueryKey<TOutput, TPageParam, TError>(
	baseKey: readonly unknown[],
	path: readonly string[],
	input?: unknown,
	skipped?: boolean,
): TaggedInfiniteQueryKey<TOutput, TPageParam, TError> {
	const meta = skipped
		? ({ type: "infinite", skipped: true } as const)
		: input === undefined || input === null
			? ({ type: "infinite" } as const)
			: ({ type: "infinite", input } as const);
	return [...baseKey, ...path, meta] as unknown as TaggedInfiniteQueryKey<
		TOutput,
		TPageParam,
		TError
	>;
}

export function buildMutationKey(
	baseKey: readonly unknown[],
	path: readonly string[],
): RspcMutationKey {
	return [...baseKey, ...path, { type: "mutation" as const }];
}

export function buildSubscriptionKey(
	baseKey: readonly unknown[],
	path: readonly string[],
	input?: unknown,
): RspcSubscriptionKey {
	const meta =
		input === undefined || input === null
			? ({ type: "subscription" } as const)
			: ({ type: "subscription", input } as const);
	return [...baseKey, ...path, meta];
}

export function buildStreamedQueryKey<TData, TError>(
	baseKey: readonly unknown[],
	path: readonly string[],
	input?: unknown,
	skipped?: boolean,
): TaggedStreamedQueryKey<TData, TError> {
	const meta = skipped
		? ({ type: "streamed", skipped: true } as const)
		: input === undefined || input === null
			? ({ type: "streamed" } as const)
			: ({ type: "streamed", input } as const);
	return [...baseKey, ...path, meta] as unknown as TaggedStreamedQueryKey<
		TData,
		TError
	>;
}
