import type {
	CallOptions,
	HasProcedureContext,
	inferProcedureContext,
	inferProcedureMiddlewareError,
	Procedure,
	Procedures,
	RspcError,
	SingleFlightOptions,
	SubscriptionOptions,
	Unsubscribable,
} from "@rspc/client";
import type {
	InfiniteData,
	InfiniteQueryObserverOptions,
	InitialDataFunction,
	MutationFunctionContext,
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
import type { Reconnect } from "./subscription";

type IsAny<T> = 0 extends 1 & T ? true : false;

/** Per-call rspc options forwarded to `@rspc/client` (signal and context are supplied directly). */
export type RspcCallOptions = Omit<
	CallOptions,
	"signal" | "context" | "contextHeaders"
>;

export interface RspcOptionExtension {
	/** Disable automatic single-flight reads while retaining ordinary invalidation. */
	singleFlight?: false | undefined;
	/** Optional rspc transport overrides (`headers`, `method`) for this call. */
	rspc?: RspcCallOptions | undefined;
}

type InputOptionField<I> =
	IsAny<I> extends true
		? { input?: any }
		: [I] extends [null]
			? { input?: null | undefined }
			: null extends I
				? { input?: I | undefined }
				: { input: I };

type IsOptionalInput<I> = [I] extends [null]
	? true
	: null extends I
		? true
		: false;

type ContextField<P extends Procedure> =
	HasProcedureContext<P> extends true
		? { context: inferProcedureContext<P> }
		: { context?: never };

type CallFields<P extends Procedure> = InputOptionField<P["input"]> &
	ContextField<P>;

type CallArgs<P extends Procedure, Options> =
	HasProcedureContext<P> extends true
		? [opts: Options]
		: IsOptionalInput<P["input"]> extends true
			? [opts?: Options]
			: [opts: Options];

// Without context, key helpers also accept partial filters for required inputs.
type KeyArgs<P extends Procedure, Filters = unknown> =
	HasProcedureContext<P> extends true
		? [opts: CallFields<P> & Filters]
		: [opts?: { input?: P["input"] | undefined; context?: never } & Filters];

type MutationFields<P extends Procedure> = {
	[K in keyof CallFields<P>]: CallFields<P>[K];
};

type MutationVariables<P extends Procedure> =
	HasProcedureContext<P> extends true
		? MutationFields<P>
		: IsOptionalInput<P["input"]> extends true
			? // biome-ignore lint/suspicious/noConfusingVoidType: TanStack Query requires void for zero-argument mutate().
				MutationFields<P> | void
			: MutationFields<P>;

type ProcMiddlewareError<P extends Procedure> =
	inferProcedureMiddlewareError<P>;
type ProcError<P extends Procedure> = RspcError<
	P["error"],
	ProcMiddlewareError<P>
>;

/**
 * Type-only brand carried by every procedure's utils so `inferInput`,
 * `inferOutput` and `inferError` work on `typeof utils.some.procedure`.
 */
export interface ProcedureTypes<P extends Procedure> {
	input: P["input"];
	output: P["output"];
	error: ProcError<P>;
}

interface ProcedureTypesBrand<P extends Procedure> {
	/** Type-only. Holds no value at runtime; read it through `inferInput`, `inferOutput` or `inferError`. */
	readonly "~types": ProcedureTypes<P>;
}

/** Base query options accepted by `queryOptions` (framework-agnostic, excludes `suspense`/`queryKey`/`queryFn`). */
export type RspcQueryObserverOptions<
	TOutput,
	TError,
	TData,
	TQueryKey extends QueryKey,
	TMiddlewareError = never,
> = OmitKeyof<
	QueryObserverOptions<
		TOutput,
		RspcError<TError, TMiddlewareError>,
		TData,
		TOutput,
		TQueryKey
	>,
	"queryKey" | "queryFn" | "suspense"
> &
	RspcOptionExtension;

export type RspcDefinedInitialDataQueryOptions<
	TOutput,
	TError,
	TData,
	TQueryKey extends QueryKey,
	TMiddlewareError = never,
> = OmitKeyof<
	RspcQueryObserverOptions<TOutput, TError, TData, TQueryKey, TMiddlewareError>,
	"initialData"
> & {
	initialData: NonUndefinedGuard<TOutput> | (() => NonUndefinedGuard<TOutput>);
};

export type RspcUndefinedInitialDataQueryOptions<
	TOutput,
	TError,
	TData,
	TQueryKey extends QueryKey,
	TMiddlewareError = never,
> = OmitKeyof<
	RspcQueryObserverOptions<TOutput, TError, TData, TQueryKey, TMiddlewareError>,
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
	TMiddlewareError = never,
> = OmitKeyof<
	QueryObserverOptions<
		TOutput,
		RspcError<TError, TMiddlewareError>,
		TData,
		TOutput,
		TQueryKey
	>,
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
	TMiddlewareError = never,
> = OmitKeyof<
	RspcQueryOptionsResult<TOutput, TError, TData, TQueryKey, TMiddlewareError>,
	"initialData"
> & {
	initialData: NonUndefinedGuard<TOutput> | (() => NonUndefinedGuard<TOutput>);
};

export type RspcSkipTokenQueryOptionsResult<
	TOutput,
	TError,
	TData,
	TQueryKey extends QueryKey,
	TMiddlewareError = never,
> = OmitKeyof<
	QueryObserverOptions<
		TOutput,
		RspcError<TError, TMiddlewareError>,
		TData,
		TOutput,
		TQueryKey
	>,
	"queryKey" | "queryFn" | "suspense"
> & {
	queryKey: TQueryKey;
	queryFn: QueryFunction<TOutput, TQueryKey> | SkipToken;
};

/** Options passed to `infiniteQueryOptions` (`input: (pageParam) => TInput`). */
export type RspcInfiniteQueryInputOptions<
	TInput,
	TOutput,
	TError,
	TData,
	TPageParam,
	TQueryKey extends QueryKey,
	TMiddlewareError = never,
> = OmitKeyof<
	InfiniteQueryObserverOptions<
		TOutput,
		RspcError<TError, TMiddlewareError>,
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
	TMiddlewareError = never,
> = OmitKeyof<
	RspcInfiniteQueryInputOptions<
		TInput,
		TOutput,
		TError,
		TData,
		TPageParam,
		TQueryKey,
		TMiddlewareError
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
	TMiddlewareError = never,
> = OmitKeyof<
	InfiniteQueryObserverOptions<
		TOutput,
		RspcError<TError, TMiddlewareError>,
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
	TMiddlewareError = never,
> = OmitKeyof<
	RspcInfiniteQueryOptionsResult<
		TOutput,
		TError,
		TData,
		TPageParam,
		TQueryKey,
		TMiddlewareError
	>,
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
	TMiddlewareError = never,
> = OmitKeyof<
	InfiniteQueryObserverOptions<
		TOutput,
		RspcError<TError, TMiddlewareError>,
		TData,
		TQueryKey,
		TPageParam
	>,
	"queryKey" | "queryFn" | "suspense"
> & {
	queryKey: TQueryKey;
	queryFn: QueryFunction<TOutput, TQueryKey, TPageParam> | SkipToken;
};

export type RspcMutationInputOptions<
	TOutput,
	TError,
	TVariables,
	TContext,
	TMiddlewareError = never,
> = OmitKeyof<
	MutationObserverOptions<
		TOutput,
		RspcError<TError, TMiddlewareError>,
		TVariables,
		TContext
	>,
	"mutationKey" | "mutationFn"
> &
	RspcOptionExtension;

export type RspcMutationOptionsResult<
	TOutput,
	TError,
	TVariables,
	TContext,
	TMiddlewareError = never,
> = OmitKeyof<
	MutationObserverOptions<
		TOutput,
		RspcError<TError, TMiddlewareError>,
		TVariables,
		TContext
	>,
	"mutationKey" | "mutationFn"
> & {
	mutationKey: RspcMutationKey;
	mutationFn: (
		variables: TVariables,
		context?: MutationFunctionContext,
	) => Promise<TOutput>;
};

type ProcedureKey<P extends Procedure> = TaggedQueryKey<
	P["output"],
	ProcError<P>
>;
type InfiniteKey<P extends Procedure, Page> = TaggedInfiniteQueryKey<
	P["output"],
	Page,
	ProcError<P>
>;
type StreamKey<P extends Procedure, Acc> = TaggedStreamedQueryKey<
	Acc,
	ProcError<P>
>;

type QueryOpts<
	P extends Procedure,
	Data,
> = RspcUndefinedInitialDataQueryOptions<
	P["output"],
	P["error"],
	Data,
	ProcedureKey<P>,
	ProcMiddlewareError<P>
> &
	CallFields<P>;

type InfiniteOpts<
	P extends Procedure,
	Page,
	Data,
> = RspcInfiniteQueryInputOptions<
	P["input"],
	P["output"],
	P["error"],
	Data,
	Page,
	InfiniteKey<P, Page>,
	ProcMiddlewareError<P>
> &
	ContextField<P>;

interface QueryUtils<P extends Procedure>
	extends NamespaceUtils,
		ProcedureTypesBrand<P> {
	/** Tagged keys use only context IDs, never the wire value. */
	queryKey(...args: KeyArgs<P>): ProcedureKey<P>;
	/** Pass `exact: true` to avoid partial matching on nested object fields. */
	queryFilter(
		...args: KeyArgs<P, OmitKeyof<QueryFilters, "queryKey">>
	): QueryFilters<ProcedureKey<P>>;
	infiniteQueryKey<TPageParam = unknown>(
		...args: KeyArgs<P>
	): InfiniteKey<P, TPageParam>;

	/** Build skipped TanStack Query v5 options when `skipToken` is passed directly. */
	queryOptions<TData = P["output"]>(
		opts: SkipToken,
	): RspcSkipTokenQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		ProcedureKey<P>,
		ProcMiddlewareError<P>
	>;
	/** Build TanStack Query v5 options with defined `initialData` (`data` is never `undefined`). */
	queryOptions<TData = P["output"]>(
		opts: RspcDefinedInitialDataQueryOptions<
			P["output"],
			P["error"],
			TData,
			ProcedureKey<P>,
			ProcMiddlewareError<P>
		> &
			CallFields<P>,
	): RspcDefinedQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		ProcedureKey<P>,
		ProcMiddlewareError<P>
	>;
	/** Build TanStack Query v5 options without `skipToken` (compatible with `useQuery`, `useSuspenseQuery`, and `queryClient.fetchQuery`). */
	queryOptions<TData = P["output"]>(
		...args: CallArgs<P, QueryOpts<P, TData>>
	): RspcQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		ProcedureKey<P>,
		ProcMiddlewareError<P>
	>;
	/** Build TanStack Query v5 options supporting `opts | skipToken` (rejected by `useSuspenseQuery`). */
	queryOptions<TData = P["output"]>(
		opts: QueryOpts<P, TData> | SkipToken,
	): RspcSkipTokenQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		ProcedureKey<P>,
		ProcMiddlewareError<P>
	>;

	/** Build skipped TanStack Query v5 infinite query options when `skipToken` is passed directly. */
	infiniteQueryOptions<
		TPageParam = unknown,
		TData = InfiniteData<P["output"], TPageParam>,
	>(
		opts: SkipToken,
	): RspcSkipTokenInfiniteQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TPageParam,
		InfiniteKey<P, TPageParam>,
		ProcMiddlewareError<P>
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
			InfiniteKey<P, TPageParam>,
			ProcMiddlewareError<P>
		> &
			ContextField<P>,
	): RspcDefinedInfiniteQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TPageParam,
		InfiniteKey<P, TPageParam>,
		ProcMiddlewareError<P>
	>;
	/** Build TanStack Query v5 infinite query options without `skipToken` (compatible with `useInfiniteQuery` and `useSuspenseInfiniteQuery`). */
	infiniteQueryOptions<
		TPageParam,
		TData = InfiniteData<P["output"], TPageParam>,
	>(
		opts: InfiniteOpts<P, TPageParam, TData>,
	): RspcInfiniteQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TPageParam,
		InfiniteKey<P, TPageParam>,
		ProcMiddlewareError<P>
	>;
	/** Build TanStack Query v5 infinite query options supporting `opts | skipToken`. */
	infiniteQueryOptions<
		TPageParam,
		TData = InfiniteData<P["output"], TPageParam>,
	>(
		opts: InfiniteOpts<P, TPageParam, TData> | SkipToken,
	): RspcSkipTokenInfiniteQueryOptionsResult<
		P["output"],
		P["error"],
		TData,
		TPageParam,
		InfiniteKey<P, TPageParam>,
		ProcMiddlewareError<P>
	>;
}

export type QueryProcedureUtils<P extends Procedure> = QueryUtils<P>;

interface MutationUtils<P extends Procedure> extends ProcedureTypesBrand<P> {
	/** Path prefix key for this procedure. */
	pathKey(): RspcPathKey;
	/** Mutation key for `useMutationState` and mutation filters. */
	mutationKey(): RspcMutationKey;
	/**
	 * Build TanStack Query v5 options for `useMutation`.
	 * Pass `context` per invocation via `mutate({ input, context })` to avoid stale auth closures.
	 */
	mutationOptions<TContext = unknown>(
		opts?: RspcMutationInputOptions<
			P["output"],
			P["error"],
			MutationVariables<P>,
			TContext,
			ProcMiddlewareError<P>
		> & { context?: never },
	): RspcMutationOptionsResult<
		P["output"],
		P["error"],
		MutationVariables<P>,
		TContext,
		ProcMiddlewareError<P>
	>;
}

export type MutationProcedureUtils<P extends Procedure> = MutationUtils<P>;

/** How `streamedQueryOptions` behaves on subsequent refetches (TanStack Query `streamedQuery`). */
export type StreamedQueryRefetchMode = "append" | "reset" | "replace";

export type RspcStreamedDefaultQueryOptions<
	TAccumulated,
	TError,
	TData,
	TQueryKey extends QueryKey,
	TMiddlewareError = never,
> = RspcUndefinedInitialDataQueryOptions<
	TAccumulated,
	TError,
	TData,
	TQueryKey,
	TMiddlewareError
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
	TMiddlewareError = never,
> = RspcUndefinedInitialDataQueryOptions<
	TAccumulated,
	TError,
	TData,
	TQueryKey,
	TMiddlewareError
> & {
	/** How refetches update existing streamed data (`"reset"` default, `"append"`, or `"replace"`). */
	refetchMode?: StreamedQueryRefetchMode | undefined;
	/** Custom reducer folding each streamed chunk into the accumulated query cache value. */
	reducer: (acc: TAccumulated, chunk: TChunk) => TAccumulated;
	/** Initial accumulated value before the first chunk arrives (and returned on empty streams). */
	initialValue: TAccumulated;
};

type StreamOpts<P extends Procedure, Data> = RspcStreamedDefaultQueryOptions<
	P["output"][],
	P["error"],
	Data,
	StreamKey<P, P["output"][]>,
	ProcMiddlewareError<P>
> &
	CallFields<P>;

type ReducerOpts<
	P extends Procedure,
	Acc,
	Data,
> = RspcStreamedReducerQueryOptions<
	P["output"],
	Acc,
	P["error"],
	Data,
	StreamKey<P, Acc>,
	ProcMiddlewareError<P>
> &
	CallFields<P>;

interface SubscriptionUtils<P extends Procedure>
	extends ProcedureTypesBrand<P> {
	/** Path prefix key for this procedure. */
	pathKey(): RspcPathKey;
	/** Deterministic identity for hashing in effects, including context IDs. */
	subscriptionKey(...args: KeyArgs<P>): RspcSubscriptionKey;
	streamedQueryKey<TAccumulated = P["output"][]>(
		...args: KeyArgs<P>
	): StreamKey<P, TAccumulated>;

	/** Subscribe over SSE; passing `skipToken` returns a no-op handle without connecting. */
	subscribe(
		...args: CallArgs<
			P,
			| (Omit<
					SubscriptionOptions<P["output"], P["error"], ProcMiddlewareError<P>>,
					"context" | "contextHeaders"
			  > &
					CallFields<P>)
			| SkipToken
		>
	): Unsubscribable;

	/** Build skipped streamed query options when `skipToken` is passed directly. */
	streamedQueryOptions<TData = P["output"][]>(
		opts: SkipToken,
	): RspcSkipTokenQueryOptionsResult<
		P["output"][],
		P["error"],
		TData,
		StreamKey<P, P["output"][]>,
		ProcMiddlewareError<P>
	>;
	/** Build TanStack Query v5 `experimental_streamedQuery` options with a custom `reducer` and `initialValue`. */
	streamedQueryOptions<TAccumulated, TData = TAccumulated>(
		opts: ReducerOpts<P, TAccumulated, TData>,
	): RspcQueryOptionsResult<
		TAccumulated,
		P["error"],
		TData,
		StreamKey<P, TAccumulated>,
		ProcMiddlewareError<P>
	>;
	/** Build TanStack Query v5 `experimental_streamedQuery` options accumulating streamed items into `P["output"][]`. */
	streamedQueryOptions<TData = P["output"][]>(
		...args: CallArgs<P, StreamOpts<P, TData>>
	): RspcQueryOptionsResult<
		P["output"][],
		P["error"],
		TData,
		StreamKey<P, P["output"][]>,
		ProcMiddlewareError<P>
	>;
	/** Build streamed query options supporting `opts | skipToken` with a custom `reducer`. */
	streamedQueryOptions<TAccumulated, TData = TAccumulated>(
		opts: ReducerOpts<P, TAccumulated, TData> | SkipToken,
	): RspcSkipTokenQueryOptionsResult<
		TAccumulated,
		P["error"],
		TData,
		StreamKey<P, TAccumulated>,
		ProcMiddlewareError<P>
	>;
	/** Build streamed query options supporting `opts | skipToken` (default array accumulation). */
	streamedQueryOptions<TData = P["output"][]>(
		opts: StreamOpts<P, TData> | SkipToken,
	): RspcSkipTokenQueryOptionsResult<
		P["output"][],
		P["error"],
		TData,
		StreamKey<P, P["output"][]>,
		ProcMiddlewareError<P>
	>;
}

export type SubscriptionProcedureUtils<P extends Procedure> =
	SubscriptionUtils<P>;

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

type AnyProcedureUtils = {
	readonly "~types": { input: unknown; output: unknown; error: unknown };
};

/** Input accepted by a procedure, e.g. `inferInput<typeof utils.users.create>`. */
export type inferInput<T extends AnyProcedureUtils> = T["~types"]["input"];
/** Output returned by a procedure, e.g. `inferOutput<typeof utils.users.get>`. */
export type inferOutput<T extends AnyProcedureUtils> = T["~types"]["output"];
/** The `RspcError` a procedure's queries, mutations and subscriptions reject with. */
export type inferError<T extends AnyProcedureUtils> = T["~types"]["error"];

/**
 * Arguments for `useSubscription` and `createSubscription`. The hooks own
 * reconnection and cancellation. They close the stream on unmount or
 * `skipToken`, and an external abort would leave their status stale.
 */
export type SubscribeArgs<P extends Procedure> = CallArgs<
	P,
	| (Omit<
			SubscriptionOptions<P["output"], P["error"], ProcMiddlewareError<P>>,
			"context" | "contextHeaders" | "signal"
	  > &
			CallFields<P> & {
				/**
				 * By default retry connection loss and Unavailable with jittered backoff.
				 * Set false to disable, or supply a policy for errors and clean completion (null).
				 * Return a delay in ms or false to stop. Attempts start at zero and
				 * reset on data. Each retry opens a new stream without replay.
				 */
				reconnect?: Reconnect<ProcedureTypes<P>["error"]>;
			})
	| SkipToken
>;

/** Diagnostic codes may gain new values. Counts refer to adapter entries before wire packing. */
export interface SingleFlightDiagnostic {
	reason:
		| "disabled"
		| "missing-manifest"
		| "not-eligible"
		| "call-overrides"
		| "overlapping-write"
		| "no-eligible-query"
		| "no-hints"
		| "no-results"
		| "stale-entry"
		| "applied"
		| "cache-error";
	candidates: number;
	received: number;
	applied: number;
}

export interface CreateTanstackQueryUtilsOptions {
	/** Observe one redacted decision per successful TanStack mutation. */
	onSingleFlight?: ((event: SingleFlightDiagnostic) => void) | undefined;
	/** Opt into automatic refreshes for eligible queries. maxReads limits matches per write. */
	singleFlight?: boolean | SingleFlightOptions | undefined;
	/**
	 * Leading key segments prepended to every generated key.
	 * Defaults to `["rspc"]` so root `pathFilter()` only matches rspc queries
	 * and never invalidates unrelated queries in a shared `QueryClient`.
	 */
	baseKey?: readonly unknown[] | undefined;
}
