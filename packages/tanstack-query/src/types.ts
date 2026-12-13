import type {
	CallOptions,
	Procedure,
	Procedures,
	RspcError,
	SubscriptionOptions,
	Unsubscribable,
} from "@rspc/client";
import type {
	InfiniteData,
	InfiniteQueryObserverOptions,
	InitialDataFunction,
	MutationObserverOptions,
	NonUndefinedGuard,
	OmitKeyof,
	QueryFilters,
	QueryFunction,
	QueryKey,
	QueryObserverOptions,
	SkipToken,
} from "@tanstack/query-core";
import type {
	RspcMutationKey,
	RspcPathKey,
	RspcSubscriptionKey,
	TaggedInfiniteQueryKey,
	TaggedQueryKey,
	TaggedStreamedQueryKey,
} from "./keys";

type IsAny<T> = 0 extends 1 & T ? true : false;

/** Per-call rspc options forwarded to `@rspc/client` (signal is supplied by TanStack Query). */
export type RspcCallOptions = Omit<CallOptions, "signal">;

export interface RspcOptionExtension {
	/** Optional rspc transport overrides (`headers`, `method`) for this call. */
	rspc?: RspcCallOptions | undefined;
}

type QueryInputArg<I> =
	IsAny<I> extends true
		? [input?: any]
		: [I] extends [null]
			? [input?: null]
			: null extends I
				? [input?: I]
				: [input: I];

type QueryInputOrSkipArg<I> =
	IsAny<I> extends true
		? [input?: any | SkipToken]
		: [I] extends [null]
			? [input?: null | SkipToken]
			: null extends I
				? [input?: I | SkipToken]
				: [input: I | SkipToken];

type MutationVariables<I> =
	IsAny<I> extends true
		? any
		: [I] extends [null]
			? // biome-ignore lint/suspicious/noConfusingVoidType: TanStack Query requires `void` TVariables to allow zero-argument `mutate()`.
				void
			: null extends I
				? // biome-ignore lint/suspicious/noConfusingVoidType: TanStack Query requires `void` in TVariables to allow zero-argument `mutate()` for nullable inputs.
					I | void
				: I;

/** Base query options accepted by `queryOptions` (framework-agnostic, excludes `suspense`/`queryKey`/`queryFn`). */
export type RspcQueryObserverOptions<
	TOutput,
	TError,
	TData,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	QueryObserverOptions<TOutput, RspcError<TError>, TData, TOutput, TQueryKey>,
	"queryKey" | "queryFn" | "suspense"
> &
	RspcOptionExtension;

export type RspcDefinedInitialDataQueryOptions<
	TOutput,
	TError,
	TData,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	RspcQueryObserverOptions<TOutput, TError, TData, TQueryKey>,
	"initialData"
> & {
	initialData: NonUndefinedGuard<TOutput> | (() => NonUndefinedGuard<TOutput>);
};

export type RspcUndefinedInitialDataQueryOptions<
	TOutput,
	TError,
	TData,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	RspcQueryObserverOptions<TOutput, TError, TData, TQueryKey>,
	"initialData"
> & {
	initialData?:
		| undefined
		| InitialDataFunction<NonUndefinedGuard<TOutput>>
		| NonUndefinedGuard<TOutput>;
};

export type RspcQueryOptionsResult<
	TOutput,
	TError,
	TData,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	QueryObserverOptions<TOutput, RspcError<TError>, TData, TOutput, TQueryKey>,
	"queryKey" | "queryFn" | "suspense"
> & {
	queryKey: TQueryKey;
	queryFn: QueryFunction<TOutput, TQueryKey>;
};

export type RspcDefinedQueryOptionsResult<
	TOutput,
	TError,
	TData,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	RspcQueryOptionsResult<TOutput, TError, TData, TQueryKey>,
	"initialData"
> & {
	initialData: NonUndefinedGuard<TOutput> | (() => NonUndefinedGuard<TOutput>);
};

export type RspcSkipTokenQueryOptionsResult<
	TOutput,
	TError,
	TData,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	QueryObserverOptions<TOutput, RspcError<TError>, TData, TOutput, TQueryKey>,
	"queryKey" | "queryFn" | "suspense"
> & {
	queryKey: TQueryKey;
	queryFn: QueryFunction<TOutput, TQueryKey> | SkipToken;
};

/** Options passed to `infiniteQueryOptions` (oRPC-style `input: (pageParam) => TInput`). */
export type RspcInfiniteQueryInputOptions<
	TInput,
	TOutput,
	TError,
	TData,
	TPageParam,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	InfiniteQueryObserverOptions<
		TOutput,
		RspcError<TError>,
		TData,
		TQueryKey,
		TPageParam
	>,
	"queryKey" | "queryFn" | "suspense"
> &
	RspcOptionExtension & {
		/** Build the procedure input from the current `pageParam`, or pass `skipToken` to disable. */
		input: ((pageParam: TPageParam) => TInput) | SkipToken;
	};

export type RspcActiveInfiniteQueryInputOptions<
	TInput,
	TOutput,
	TError,
	TData,
	TPageParam,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	InfiniteQueryObserverOptions<
		TOutput,
		RspcError<TError>,
		TData,
		TQueryKey,
		TPageParam
	>,
	"queryKey" | "queryFn" | "suspense"
> &
	RspcOptionExtension & {
		/** Build the procedure input from the current `pageParam`. */
		input: (pageParam: TPageParam) => TInput;
	};

export type RspcDefinedInfiniteQueryInputOptions<
	TInput,
	TOutput,
	TError,
	TData,
	TPageParam,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	RspcActiveInfiniteQueryInputOptions<
		TInput,
		TOutput,
		TError,
		TData,
		TPageParam,
		TQueryKey
	>,
	"initialData"
> & {
	initialData:
		| NonUndefinedGuard<InfiniteData<TOutput, TPageParam>>
		| (() => NonUndefinedGuard<InfiniteData<TOutput, TPageParam>>);
};

export type RspcInfiniteQueryOptionsResult<
	TOutput,
	TError,
	TData,
	TPageParam,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	InfiniteQueryObserverOptions<
		TOutput,
		RspcError<TError>,
		TData,
		TQueryKey,
		TPageParam
	>,
	"queryKey" | "queryFn" | "suspense"
> & {
	queryKey: TQueryKey;
	queryFn: QueryFunction<TOutput, TQueryKey, TPageParam>;
};

export type RspcDefinedInfiniteQueryOptionsResult<
	TOutput,
	TError,
	TData,
	TPageParam,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	RspcInfiniteQueryOptionsResult<TOutput, TError, TData, TPageParam, TQueryKey>,
	"initialData"
> & {
	initialData:
		| NonUndefinedGuard<InfiniteData<TOutput, TPageParam>>
		| (() => NonUndefinedGuard<InfiniteData<TOutput, TPageParam>>);
};

export type RspcSkipTokenInfiniteQueryOptionsResult<
	TOutput,
	TError,
	TData,
	TPageParam,
	TQueryKey extends QueryKey,
> = OmitKeyof<
	InfiniteQueryObserverOptions<
		TOutput,
		RspcError<TError>,
		TData,
		TQueryKey,
		TPageParam
	>,
	"queryKey" | "queryFn" | "suspense"
> & {
	queryKey: TQueryKey;
	queryFn: QueryFunction<TOutput, TQueryKey, TPageParam> | SkipToken;
};

export type RspcMutationInputOptions<TOutput, TError, TVariables, TContext> =
	OmitKeyof<
		MutationObserverOptions<TOutput, RspcError<TError>, TVariables, TContext>,
		"mutationKey" | "mutationFn"
	> &
		RspcOptionExtension;

export type RspcMutationOptionsResult<TOutput, TError, TVariables, TContext> =
	OmitKeyof<
		MutationObserverOptions<TOutput, RspcError<TError>, TVariables, TContext>,
		"mutationKey" | "mutationFn"
	> & {
		mutationKey: RspcMutationKey;
		mutationFn: (variables: TVariables) => Promise<TOutput>;
	};

export interface QueryProcedureUtils<P extends Procedure> {
	/** Path prefix key matching all queries (regular and infinite) for this procedure. */
	pathKey(): RspcPathKey;
	/** Filter object matching all queries for this procedure (for `invalidateQueries`, `cancelQueries`, etc.). */
	pathFilter(filters?: OmitKeyof<QueryFilters, "queryKey">): QueryFilters;
	/**
	 * `DataTag`-typed query key for `getQueryData`, `setQueryData`, `invalidateQueries`, etc.
	 * Note: TanStack Query matches keys by prefix unless `{ exact: true }` is passed in filters.
	 */
	queryKey(
		...args: [input?: P["input"]]
	): TaggedQueryKey<P["output"], RspcError<P["error"]>>;
	/**
	 * Filter object for this query key. Pass `{ exact: true }` in `filters` to avoid
	 * TanStack Query's default partial/prefix matching on nested object fields.
	 */
	queryFilter(
		input?: P["input"],
		filters?: OmitKeyof<QueryFilters, "queryKey">,
	): QueryFilters<TaggedQueryKey<P["output"], RspcError<P["error"]>>>;
	/** `DataTag`-typed query key for an infinite query. */
	infiniteQueryKey<TPageParam = unknown>(
		...args: [input?: P["input"]]
	): TaggedInfiniteQueryKey<P["output"], TPageParam, RspcError<P["error"]>>;

	/** Build skipped TanStack Query v5 options when `skipToken` is passed directly. */
	queryOptions<TData = P["output"]>(
		input: SkipToken,
		opts?: RspcUndefinedInitialDataQueryOptions<
			P["output"],
			P["error"],
			TData,
			TaggedQueryKey<P["output"], RspcError<P["error"]>>
		>,
	): RspcSkipTokenQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TaggedQueryKey<P["output"], RspcError<P["error"]>>
	>;
	/** Build TanStack Query v5 options with defined `initialData` (`data` is never `undefined`). */
	queryOptions<TData = P["output"]>(
		...args: [
			...QueryInputArg<P["input"]>,
			opts: RspcDefinedInitialDataQueryOptions<
				P["output"],
				P["error"],
				TData,
				TaggedQueryKey<P["output"], RspcError<P["error"]>>
			>,
		]
	): RspcDefinedQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TaggedQueryKey<P["output"], RspcError<P["error"]>>
	>;
	/** Build TanStack Query v5 options without `skipToken` (compatible with `useQuery`, `useSuspenseQuery`, and `queryClient.fetchQuery`). */
	queryOptions<TData = P["output"]>(
		...args: [
			...QueryInputArg<P["input"]>,
			opts?: RspcUndefinedInitialDataQueryOptions<
				P["output"],
				P["error"],
				TData,
				TaggedQueryKey<P["output"], RspcError<P["error"]>>
			>,
		]
	): RspcQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TaggedQueryKey<P["output"], RspcError<P["error"]>>
	>;
	/** Build TanStack Query v5 options supporting `skipToken` as the input. */
	queryOptions<TData = P["output"]>(
		...args: [
			...QueryInputOrSkipArg<P["input"]>,
			opts?: RspcUndefinedInitialDataQueryOptions<
				P["output"],
				P["error"],
				TData,
				TaggedQueryKey<P["output"], RspcError<P["error"]>>
			>,
		]
	): RspcSkipTokenQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TaggedQueryKey<P["output"], RspcError<P["error"]>>
	>;

	/** Build TanStack Query v5 infinite query options with defined `initialData`. */
	infiniteQueryOptions<
		TPageParam,
		TData = InfiniteData<P["output"], TPageParam>,
	>(
		opts: RspcDefinedInfiniteQueryInputOptions<
			P["input"],
			P["output"],
			P["error"],
			TData,
			TPageParam,
			TaggedInfiniteQueryKey<P["output"], TPageParam, RspcError<P["error"]>>
		>,
	): RspcDefinedInfiniteQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TPageParam,
		TaggedInfiniteQueryKey<P["output"], TPageParam, RspcError<P["error"]>>
	>;
	/** Build TanStack Query v5 infinite query options without `skipToken` (compatible with `useInfiniteQuery` and `useSuspenseInfiniteQuery`). */
	infiniteQueryOptions<
		TPageParam,
		TData = InfiniteData<P["output"], TPageParam>,
	>(
		opts: RspcActiveInfiniteQueryInputOptions<
			P["input"],
			P["output"],
			P["error"],
			TData,
			TPageParam,
			TaggedInfiniteQueryKey<P["output"], TPageParam, RspcError<P["error"]>>
		>,
	): RspcInfiniteQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TPageParam,
		TaggedInfiniteQueryKey<P["output"], TPageParam, RspcError<P["error"]>>
	>;
	/** Build TanStack Query v5 infinite query options supporting `input: skipToken`. */
	infiniteQueryOptions<
		TPageParam,
		TData = InfiniteData<P["output"], TPageParam>,
	>(
		opts: RspcInfiniteQueryInputOptions<
			P["input"],
			P["output"],
			P["error"],
			TData,
			TPageParam,
			TaggedInfiniteQueryKey<P["output"], TPageParam, RspcError<P["error"]>>
		>,
	): RspcSkipTokenInfiniteQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TPageParam,
		TaggedInfiniteQueryKey<P["output"], TPageParam, RspcError<P["error"]>>
	>;
}

export interface MutationProcedureUtils<P extends Procedure> {
	/** Path prefix key for this procedure. */
	pathKey(): RspcPathKey;
	/** Mutation key for `useMutationState` and mutation filters. */
	mutationKey(): RspcMutationKey;
	/** Build TanStack Query v5 options for `useMutation`. */
	mutationOptions<TContext = unknown>(
		opts?: RspcMutationInputOptions<
			P["output"],
			P["error"],
			MutationVariables<P["input"]>,
			TContext
		>,
	): RspcMutationOptionsResult<
		P["output"],
		P["error"],
		MutationVariables<P["input"]>,
		TContext
	>;
}

/** How `streamedQueryOptions` behaves on subsequent refetches (TanStack Query `streamedQuery`). */
export type StreamedQueryRefetchMode = "append" | "reset" | "replace";

export type RspcStreamedDefaultQueryOptions<
	TAccumulated,
	TError,
	TData,
	TQueryKey extends QueryKey,
> = RspcUndefinedInitialDataQueryOptions<
	TAccumulated,
	TError,
	TData,
	TQueryKey
> & {
	/** How refetches update existing streamed data (`"reset"` default, `"append"`, or `"replace"`). */
	refetchMode?: StreamedQueryRefetchMode | undefined;
	reducer?: never;
	initialValue?: never;
};

export type RspcStreamedReducerQueryOptions<
	TChunk,
	TAccumulated,
	TError,
	TData,
	TQueryKey extends QueryKey,
> = RspcUndefinedInitialDataQueryOptions<
	TAccumulated,
	TError,
	TData,
	TQueryKey
> & {
	/** How refetches update existing streamed data (`"reset"` default, `"append"`, or `"replace"`). */
	refetchMode?: StreamedQueryRefetchMode | undefined;
	/** Custom reducer folding each streamed chunk into the accumulated query cache value. */
	reducer: (acc: TAccumulated, chunk: TChunk) => TAccumulated;
	/** Initial accumulated value before the first chunk arrives (and returned on empty streams). */
	initialValue: TAccumulated;
};

export interface SubscriptionProcedureUtils<P extends Procedure> {
	/** Path prefix key for this procedure. */
	pathKey(): RspcPathKey;
	/** Deterministic key for hashing subscription identity in effects (`hashKey`). */
	subscriptionKey(...args: [input?: P["input"]]): RspcSubscriptionKey;
	/** `DataTag`-typed query key for a `streamedQueryOptions` cache entry. */
	streamedQueryKey<TAccumulated = P["output"][]>(
		...args: [input?: P["input"]]
	): TaggedStreamedQueryKey<TAccumulated, RspcError<P["error"]>>;
	/** Subscribe over SSE; passing `skipToken` as input returns a no-op handle without connecting. */
	subscribe(
		...args: [
			...QueryInputOrSkipArg<P["input"]>,
			opts?: SubscriptionOptions<P["output"], P["error"]>,
		]
	): Unsubscribable;

	/** Build skipped streamed query options when `skipToken` is passed directly. */
	streamedQueryOptions<TAccumulated = P["output"][], TData = TAccumulated>(
		input: SkipToken,
		opts?:
			| RspcStreamedDefaultQueryOptions<
					TAccumulated,
					P["error"],
					TData,
					TaggedStreamedQueryKey<TAccumulated, RspcError<P["error"]>>
			  >
			| RspcStreamedReducerQueryOptions<
					P["output"],
					TAccumulated,
					P["error"],
					TData,
					TaggedStreamedQueryKey<TAccumulated, RspcError<P["error"]>>
			  >,
	): RspcSkipTokenQueryOptionsResult<
		TAccumulated,
		P["error"],
		TData,
		TaggedStreamedQueryKey<TAccumulated, RspcError<P["error"]>>
	>;
	/** Build TanStack Query v5 `experimental_streamedQuery` options with a custom `reducer` and `initialValue`. */
	streamedQueryOptions<TAccumulated, TData = TAccumulated>(
		...args: [
			...QueryInputArg<P["input"]>,
			opts: RspcStreamedReducerQueryOptions<
				P["output"],
				TAccumulated,
				P["error"],
				TData,
				TaggedStreamedQueryKey<TAccumulated, RspcError<P["error"]>>
			>,
		]
	): RspcQueryOptionsResult<
		TAccumulated,
		P["error"],
		TData,
		TaggedStreamedQueryKey<TAccumulated, RspcError<P["error"]>>
	>;
	/** Build TanStack Query v5 `experimental_streamedQuery` options accumulating streamed items into `P["output"][]`. */
	streamedQueryOptions<TData = P["output"][]>(
		...args: [
			...QueryInputArg<P["input"]>,
			opts?: RspcStreamedDefaultQueryOptions<
				P["output"][],
				P["error"],
				TData,
				TaggedStreamedQueryKey<P["output"][], RspcError<P["error"]>>
			>,
		]
	): RspcQueryOptionsResult<
		P["output"][],
		P["error"],
		TData,
		TaggedStreamedQueryKey<P["output"][], RspcError<P["error"]>>
	>;
	/** Build streamed query options supporting `skipToken` as input with a custom `reducer`. */
	streamedQueryOptions<TAccumulated, TData = TAccumulated>(
		...args: [
			...QueryInputOrSkipArg<P["input"]>,
			opts: RspcStreamedReducerQueryOptions<
				P["output"],
				TAccumulated,
				P["error"],
				TData,
				TaggedStreamedQueryKey<TAccumulated, RspcError<P["error"]>>
			>,
		]
	): RspcSkipTokenQueryOptionsResult<
		TAccumulated,
		P["error"],
		TData,
		TaggedStreamedQueryKey<TAccumulated, RspcError<P["error"]>>
	>;
	/** Build streamed query options supporting `skipToken` as input (default array accumulation). */
	streamedQueryOptions<TData = P["output"][]>(
		...args: [
			...QueryInputOrSkipArg<P["input"]>,
			opts?: RspcStreamedDefaultQueryOptions<
				P["output"][],
				P["error"],
				TData,
				TaggedStreamedQueryKey<P["output"][], RspcError<P["error"]>>
			>,
		]
	): RspcSkipTokenQueryOptionsResult<
		P["output"][],
		P["error"],
		TData,
		TaggedStreamedQueryKey<P["output"][], RspcError<P["error"]>>
	>;
}

export interface NamespaceUtils {
	/** Path prefix key matching all rspc queries under this router namespace. */
	pathKey(): RspcPathKey;
	/** Filter object matching all rspc queries under this router namespace. */
	pathFilter(filters?: OmitKeyof<QueryFilters, "queryKey">): QueryFilters;
}

export type ProcedureUtils<P extends Procedure> = P["kind"] extends "query"
	? QueryProcedureUtils<P>
	: P["kind"] extends "mutation"
		? MutationProcedureUtils<P>
		: P["kind"] extends "subscription"
			? SubscriptionProcedureUtils<P>
			: never;

export type TanstackQueryUtils<P extends Procedures> = NamespaceUtils & {
	[K in keyof P]: P[K] extends Procedure
		? ProcedureUtils<P[K]>
		: P[K] extends Procedures
			? TanstackQueryUtils<P[K]>
			: never;
};

export interface CreateTanstackQueryUtilsOptions {
	/**
	 * Leading key segments prepended to every generated key.
	 * Defaults to `["rspc"]` so root `pathFilter()` only matches rspc queries
	 * and never invalidates unrelated queries in a shared `QueryClient`.
	 */
	baseKey?: readonly unknown[] | undefined;
}
