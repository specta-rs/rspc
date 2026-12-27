import type {
  CallOptions,
  ContextBindable,
  ContextRequired,
  CursorDescriptor,
  IdleContext,
  inferProcedureMiddlewareError,
  Procedure,
  Procedures,
  ResumeGated,
  RspcError,
  RspcMutationError,
  SubscriptionOptions,
  SubscriptionsRequired,
  UnboundContext,
  Unsubscribable,
  ViewType,
  WireCodec,
} from "@rspc/client";
import type {
  GetNextPageParamFunction,
  GetPreviousPageParamFunction,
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

import type { FreshnessEngine, OptimisticEngine } from "./engine";
import type {
  RspcInfiniteQueryKey,
  RspcMutationKey,
  RspcSubscriptionKey,
  TaggedInfiniteQueryKey,
  TaggedQueryKey,
  TaggedStreamedQueryKey,
} from "./keys";
import type { Reconnect } from "./subscription";

type IsAny<T> = 0 extends 1 & T ? true : false;

export type JsonValue =
  | string
  | number
  | boolean
  | null
  | readonly JsonValue[]
  | { readonly [key: string]: JsonValue | undefined };

/** Per-call rspc options forwarded to `@rspc/client`. TanStack supplies the signal. */
export type RspcCallOptions = Omit<CallOptions, "signal">;

export interface RspcOptionExtension {
  /** Disable automatic single-flight reads while retaining ordinary invalidation. */
  singleFlight?: false | undefined;
  /** Optional rspc transport overrides (`headers`, `method`) for this call. */
  rspc?: RspcCallOptions | undefined;
}

/** Options of queries, on top of TanStack's and {@link RspcOptionExtension}. */
export interface RspcReadExtension extends RspcOptionExtension {
  /** Set `false` to show server data only, without the optimistic writes of mutations. */
  optimistic?: boolean | undefined;
}

type InputOptionField<I> =
  IsAny<I> extends true
    ? { input?: any }
    : [I] extends [null]
      ? { input?: null | undefined }
      : null extends I
        ? { input?: I | undefined }
        : { input: I };

type IsOptionalInput<I> = [I] extends [null] ? true : null extends I ? true : false;

type CallArgs<P extends Procedure, Options> =
  IsOptionalInput<P["input"]> extends true ? [opts?: Options] : [opts: Options];

// Key helpers also accept partial filters for required inputs.
type KeyArgs<P extends Procedure, Filters = unknown> = [
  opts?: { input?: P["input"] | undefined } & Filters,
];

/**
 * What `mutate` takes: the procedure input itself.
 * Exact unit `()` (`null`) accepts `void` only (rejecting `mutate(null)` and accidental
 * `onClick={mutate}`); nullable `Option<T>` (`T | null`) requires explicit `mutate(null)`.
 */
export type MutationVariables<Input> =
  IsAny<Input> extends true ? any : [Input] extends [null] ? void : Input;

/**
 * `SkipToken` if a view with bindings `B` may be idle on context (loading `undefined` or
 * signed-out `null` on a required key), which rules out suspense.
 * All other types depend on the procedure alone, so views share them.
 */
type SkipWhileIdle<P extends Procedure, B> = [IdleContext<P, B>] extends [never]
  ? never
  : SkipToken;

/** The methods, or an error naming the context that a view with bindings `B` lacks. */
type Callable<P extends Procedure, B, Methods> = [UnboundContext<P, B>] extends [never]
  ? Methods
  : Record<Exclude<keyof Methods, "~types">, ContextRequired<UnboundContext<P, B>>>;

type ProcMiddlewareError<P extends Procedure> = inferProcedureMiddlewareError<P>;
type ProcError<P extends Procedure> = RspcError<P["error"], ProcMiddlewareError<P>>;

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

type ObserverOptions<T> = Omit<T, "queryKey" | "queryFn" | "suspense">;
type Defined<T, Output> = Omit<T, "initialData"> & {
  initialData: NonUndefinedGuard<Output> | (() => NonUndefinedGuard<Output>);
};
type QueryResult<T, Key, Fn> = T & { queryKey: Key; queryFn: Fn };

// Share the observer options while keeping the result's queryFn callable
// unless an overload explicitly accepts skipToken.
type QueryBase<Out, Err, Data, Key extends QueryKey, Middleware> = ObserverOptions<
  QueryObserverOptions<Out, RspcError<Err, Middleware>, Data, Out, Key>
>;

export type RspcQueryObserverOptions<Out, Err, Data, Key extends QueryKey, M = never> = QueryBase<
  Out,
  Err,
  Data,
  Key,
  M
> &
  RspcReadExtension;

export type RspcDefinedInitialDataQueryOptions<
  Out,
  Err,
  Data,
  Key extends QueryKey,
  M = never,
> = Defined<RspcQueryObserverOptions<Out, Err, Data, Key, M>, Out>;

export type RspcUndefinedInitialDataQueryOptions<
  Out,
  Err,
  Data,
  Key extends QueryKey,
  M = never,
> = OmitKeyof<RspcQueryObserverOptions<Out, Err, Data, Key, M>, "initialData"> & {
  initialData?: InitialDataFunction<NonUndefinedGuard<Out>> | NonUndefinedGuard<Out> | undefined;
};

export type RspcQueryOptionsResult<Out, Err, Data, Key extends QueryKey, M = never> = QueryResult<
  QueryBase<Out, Err, Data, Key, M>,
  Key,
  QueryFunction<Out, Key>
>;

export type RspcDefinedQueryOptionsResult<
  Out,
  Err,
  Data,
  Key extends QueryKey,
  M = never,
> = Defined<RspcQueryOptionsResult<Out, Err, Data, Key, M>, Out>;

export type RspcSkipTokenQueryOptionsResult<
  Out,
  Err,
  Data,
  Key extends QueryKey,
  M = never,
> = QueryResult<QueryBase<Out, Err, Data, Key, M>, Key, QueryFunction<Out, Key> | SkipToken>;

type Pager<TInput, Page> = {
  /** Build the procedure input from the current page parameter. */
  input: (page: Page) => TInput;
  initialPageParam: Page;
  /** Distinguish pagers with the same initial parameter and first input. */
  pagerKey?: string;
};

type InfiniteBase<Out, Err, Data, Page, Key extends QueryKey, M> = ObserverOptions<
  InfiniteQueryObserverOptions<Out, RspcError<Err, M>, Data, Key, Page>
>;

export type RspcInfiniteQueryInputOptions<
  Input,
  Out,
  Err,
  Data,
  Page,
  Key extends QueryKey,
  M = never,
> = InfiniteBase<Out, Err, Data, Page, Key, M> & RspcReadExtension & Pager<Input, Page>;

export type RspcDefinedInfiniteQueryInputOptions<
  Input,
  Out,
  Err,
  Data,
  Page,
  Key extends QueryKey,
  M = never,
> = Defined<
  RspcInfiniteQueryInputOptions<Input, Out, Err, Data, Page, Key, M>,
  InfiniteData<Out, Page>
>;

export type RspcInfiniteQueryOptionsResult<
  Out,
  Err,
  Data,
  Page,
  Key extends QueryKey,
  M = never,
> = QueryResult<InfiniteBase<Out, Err, Data, Page, Key, M>, Key, QueryFunction<Out, Key, Page>>;

export type RspcDefinedInfiniteQueryOptionsResult<
  Out,
  Err,
  Data,
  Page,
  Key extends QueryKey,
  M = never,
> = Defined<RspcInfiniteQueryOptionsResult<Out, Err, Data, Page, Key, M>, InfiniteData<Out, Page>>;

export type RspcSkipTokenInfiniteQueryOptionsResult<
  Out,
  Err,
  Data,
  Page,
  Key extends QueryKey,
  M = never,
> = QueryResult<
  InfiniteBase<Out, Err, Data, Page, Key, M>,
  Key,
  QueryFunction<Out, Key, Page> | SkipToken
>;

// ---- Declarative pagination cursor type inference ----

type AtPath<T, Path extends readonly string[]> = Path extends readonly [
  infer Head extends string,
  ...infer Tail extends readonly string[],
]
  ? Head extends keyof NonNullable<T>
    ? Tail extends readonly []
      ? NonNullable<T>[Head]
      : AtPath<NonNullable<T>[Head], Tail>
    : never
  : never;

type CursorOf<P extends Procedure> = P extends { cursor: infer C extends CursorDescriptor }
  ? C
  : never;

type HasCursor<P extends Procedure> = [CursorOf<P>] extends [never] ? false : true;

type CursorField<P extends Procedure> = CursorOf<P>["field"] & keyof P["input"];

type CursorDecodedVal<P extends Procedure> = NonNullable<AtPath<P["output"], CursorOf<P>["next"]>>;

type IsJsonCursor<P extends Procedure> = [CursorDecodedVal<P>] extends [JsonValue] ? true : false;

type CursorInitialMode<P extends Procedure> = CursorOf<P>["initial"];

type CursorFilters<P extends Procedure> = Omit<P["input"], CursorField<P>> & {
  [K in CursorField<P>]?: never;
};

type RequiredKeys<T> = {
  [K in keyof T]-?: Omit<T, K> extends T ? never : K;
}[keyof T];

type CursorFilterInput<P extends Procedure> = [
  RequiredKeys<Omit<P["input"], CursorField<P>>>,
] extends [never]
  ? { input?: CursorFilters<P> | undefined }
  : { input: CursorFilters<P> };

type CursorInitialParamField<P extends Procedure, Page> =
  CursorInitialMode<P> extends "required"
    ? { initialPageParam: Exclude<Page, null> }
    : { initialPageParam?: Page | undefined };

type AutoPageParam<P extends Procedure, Page> =
  CursorInitialMode<P> extends "required" ? Exclude<Page, null> : Page;

type AutoInfiniteBase<P extends Procedure, Page, Data> = Omit<
  InfiniteBase<
    P["output"],
    P["error"],
    Data,
    AutoPageParam<P, Page>,
    InfiniteKey<P, AutoPageParam<P, Page>>,
    ProcMiddlewareError<P>
  >,
  "initialPageParam" | "getNextPageParam" | "getPreviousPageParam"
> &
  RspcReadExtension &
  CursorFilterInput<P> &
  CursorInitialParamField<P, Page> & {
    getNextPageParam?: GetNextPageParamFunction<AutoPageParam<P, Page>, P["output"]> | undefined;
    getPreviousPageParam?:
      | GetPreviousPageParamFunction<AutoPageParam<P, Page>, P["output"]>
      | undefined;
    pagerKey?: string | undefined;
  };

type AutoJsonInfiniteOpts<P extends Procedure, Data> = AutoInfiniteBase<
  P,
  CursorDecodedVal<P> | null,
  Data
> & { cursor?: never };

type AutoCodecInfiniteOpts<P extends Procedure, Wire extends JsonValue, Data> = AutoInfiniteBase<
  P,
  Wire | null,
  Data
> & {
  /** Encode/decode non-JSON cursors (e.g. `u64` for `bigint`) so TanStack `pageParams` stay JSON-safe. */
  cursor: WireCodec<CursorDecodedVal<P>, Wire>;
};

type CanOmitAutoArgs<P extends Procedure> =
  CursorInitialMode<P> extends "required"
    ? false
    : [RequiredKeys<Omit<P["input"], CursorField<P>>>] extends [never]
      ? true
      : false;

type AutoJsonArgs<P extends Procedure, Data> =
  CanOmitAutoArgs<P> extends true
    ? [opts?: AutoJsonInfiniteOpts<P, Data>]
    : [opts: AutoJsonInfiniteOpts<P, Data>];

type AutoKeyBase<P extends Procedure, Page> = CursorFilterInput<P> &
  CursorInitialParamField<P, Page> & { pagerKey?: string | undefined };

type AutoJsonKeyOpts<P extends Procedure> = AutoKeyBase<P, CursorDecodedVal<P> | null> & {
  cursor?: never;
};

type AutoCodecKeyOpts<P extends Procedure, Wire extends JsonValue> = AutoKeyBase<P, Wire | null> & {
  cursor: WireCodec<CursorDecodedVal<P>, Wire>;
};

type AutoJsonKeyArgs<P extends Procedure> =
  CanOmitAutoArgs<P> extends true ? [opts?: AutoJsonKeyOpts<P>] : [opts: AutoJsonKeyOpts<P>];

// ---- End declarative pagination helpers ----

type QueryTarget<In, Out> = {
  readonly "~types": { input: In; output: Out };
  // Only queries have one.
  queryFilter(...args: any[]): unknown;
};

// The last signature of `infiniteQueryKey` returns the exact key of a declarative cursor.
type PageParamOf<T> = T extends { infiniteQueryKey(...args: any[]): infer Key }
  ? [Key] extends [never]
    ? unknown
    : Key extends TaggedInfiniteQueryKey<any, infer Page, any>
      ? Page
      : unknown
  : unknown;

/**
 * Describes how a write changes the data of queries. Each reducer gets the data of every cached
 * input of the query, and that input, and returns the changed data. It must not modify `data`.
 *
 * The query only names a procedure: whichever view it is taken from, a write shows up in queries of
 * the identity it was issued under and in no others. There is no way to read other queries here,
 * because a reducer runs again whenever the data below it changes.
 */
export interface OptimisticUpdate {
  <In, Out>(query: QueryTarget<In, Out>, apply: (data: Out, queryInput: In) => Out): void;
  /** The same for `infiniteQueryOptions()`, whose data is the list of loaded pages. */
  infinite<In, Out, Q>(
    query: Q & QueryTarget<In, Out>,
    apply: (
      data: InfiniteData<Out, PageParamOf<Q>>,
      queryInput: In,
    ) => InfiniteData<Out, PageParamOf<Q>>,
  ): void;
}

/** One submitted call. */
export interface OptimisticWrite<Input> {
  readonly input: Input;
  /** Submission order within the `QueryClient`. Unique, so `-seq` makes a temporary numeric ID. */
  readonly seq: number;
}

export interface RspcMutationExtension<Vars> extends RspcOptionExtension {
  /**
   * Show the write before the server confirms it. Requires `optimistic: optimistic()` from
   * `@rspc/tanstack-query/optimistic` in `createTanstackQueryUtils()`.
   *
   * Called once, when the write is submitted.
   */
  optimistic?: ((write: OptimisticWrite<Vars>, update: OptimisticUpdate) => void) | undefined;
}

type MutationBase<Out, Err, Vars, Ctx, M> = OmitKeyof<
  MutationObserverOptions<Out, RspcMutationError<Err, M>, Vars, Ctx>,
  "mutationKey" | "mutationFn"
>;

export type RspcMutationInputOptions<Out, Err, Vars, Ctx, M = never> = MutationBase<
  Out,
  Err,
  Vars,
  Ctx,
  M
> &
  RspcMutationExtension<Vars>;

export type RspcMutationOptionsResult<Out, Err, Vars, Ctx, M = never> = MutationBase<
  Out,
  Err,
  Vars,
  Ctx,
  M
> & {
  mutationKey: RspcMutationKey;
  mutationFn: (variables: Vars, context?: MutationFunctionContext) => Promise<Out>;
};

type ProcedureKey<P extends Procedure> = TaggedQueryKey<P["output"], ProcError<P>>;
type InfiniteKey<P extends Procedure, Page> = TaggedInfiniteQueryKey<
  P["output"],
  Page,
  ProcError<P>
>;
type StreamKey<P extends Procedure, Acc> = TaggedStreamedQueryKey<Acc, ProcError<P>>;

type QueryOpts<P extends Procedure, Data> = RspcUndefinedInitialDataQueryOptions<
  P["output"],
  P["error"],
  Data,
  ProcedureKey<P>,
  ProcMiddlewareError<P>
> &
  InputOptionField<P["input"]>;

type InfiniteOpts<P extends Procedure, Page, Data> = RspcInfiniteQueryInputOptions<
  P["input"],
  P["output"],
  P["error"],
  Data,
  Page,
  InfiniteKey<P, Page>,
  ProcMiddlewareError<P>
>;

type ReadResult<P extends Procedure, Data, Skip = never> = QueryResult<
  QueryBase<P["output"], P["error"], Data, ProcedureKey<P>, ProcMiddlewareError<P>>,
  ProcedureKey<P>,
  QueryFunction<P["output"], ProcedureKey<P>> | Skip
>;
type PageResult<P extends Procedure, Page, Data, Skip = never> = QueryResult<
  InfiniteBase<P["output"], P["error"], Data, Page, InfiniteKey<P, Page>, ProcMiddlewareError<P>>,
  InfiniteKey<P, Page>,
  QueryFunction<P["output"], InfiniteKey<P, Page>, Page> | Skip
>;

// Omitting `select` / `initialData` / `placeholderData` lets a ternary like
// `useQuery(cond ? api.x.queryOptions({ input, select }) : api.x.queryOptions(skipToken))`
// preserve `select`'s narrowed return type instead of widening it back to `P["output"]`.
type SkippedQueryResult<P extends Procedure> = Omit<
  QueryBase<P["output"], P["error"], never, ProcedureKey<P>, ProcMiddlewareError<P>>,
  "select" | "initialData" | "placeholderData"
> & {
  queryKey: ProcedureKey<P>;
  queryFn: SkipToken;
};

type SkippedInfiniteResult<P extends Procedure, Page = never> = {
  queryKey: InfiniteKey<P, Page>;
  queryFn: SkipToken;
  initialPageParam: Page;
  getNextPageParam: (lastPage: P["output"]) => undefined;
  retry?: boolean | number | ((failureCount: number, error: ProcError<P>) => boolean);
};

type SkippedStreamResult<P extends Procedure, Acc = P["output"][]> = Omit<
  QueryBase<Acc, P["error"], never, StreamKey<P, Acc>, ProcMiddlewareError<P>>,
  "select" | "initialData" | "placeholderData"
> & {
  queryKey: StreamKey<P, Acc>;
  queryFn: SkipToken;
};

type AutoJsonPage<P extends Procedure> = AutoPageParam<P, CursorDecodedVal<P> | null>;

type AutoInfiniteFilterOpts<P extends Procedure> = {
  input?: Omit<P["input"], CursorField<P>> | undefined;
} & OmitKeyof<QueryFilters, "queryKey">;

type DeclarativePartialKeyArgs<P extends Procedure> = [
  opts?: {
    input?: (CursorInitialMode<P> extends "required" ? CursorFilters<P> : never) | undefined;
    initialPageParam?: never;
    pagerKey?: never;
    cursor?: never;
  },
];

/** Always available: an unbound key matches every identity, a bound one only its own. */
interface QueryFilterUtils<P extends Procedure> extends NamespaceUtils, ProcedureTypesBrand<P> {
  /** Pass `exact: true` to avoid partial matching on nested object fields. */
  queryFilter(
    ...args: KeyArgs<P, OmitKeyof<QueryFilters, "queryKey">>
  ): QueryFilters<ProcedureKey<P>>;
  /** Partial filter matching infinite queries for this procedure across pagers. */
  infiniteQueryFilter(...args: KeyArgs<P, OmitKeyof<QueryFilters, "queryKey">>): QueryFilters;
}

interface ExactQueryUtils<P extends Procedure, Skip> {
  /** Tagged keys use only context IDs, never the wire value. */
  queryKey(...args: KeyArgs<P>): ProcedureKey<P>;

  /** A possible skipToken excludes suspense. Defined initial data keeps data required. */
  queryOptions(opts: SkipToken): SkippedQueryResult<P>;
  queryOptions<Data = P["output"]>(
    opts: Defined<QueryOpts<P, Data>, P["output"]>,
  ): Defined<ReadResult<P, Data, Skip>, P["output"]>;
  queryOptions<Data = P["output"]>(
    ...args: CallArgs<P, QueryOpts<P, Data>>
  ): ReadResult<P, Data, Skip>;
  queryOptions<Data = P["output"]>(
    opts: QueryOpts<P, Data> | SkipToken,
  ): ReadResult<P, Data, SkipToken>;
}

// Overload order matters: intersected signatures resolve left to right, and `ReturnType`
// reads the last `infiniteQueryKey` signature, so the branded exact key always comes last.
type PagerKeyMethod<P extends Procedure> = {
  /** Exact key, with the same page builder and initial parameter as the options. */
  infiniteQueryKey<Page>(opts: Pager<P["input"], Page>): InfiniteKey<P, Page>;
};

type PartialKeyMethod<Args extends unknown[]> = {
  /** Partial key for matching across pagers. */
  infiniteQueryKey(...args: Args): RspcInfiniteQueryKey;
};

type CodecKeyMethod<P extends Procedure> = {
  /** Exact key for a declarative cursor with a wire codec. */
  infiniteQueryKey<Wire extends JsonValue>(
    opts: AutoCodecKeyOpts<P, Wire>,
  ): InfiniteKey<P, AutoPageParam<P, Wire | null>>;
};

type SkipPagerOptions<P extends Procedure> = {
  infiniteQueryOptions(opts: SkipToken): SkippedInfiniteResult<P>;
};

interface PagerOptions<P extends Procedure, Skip> {
  infiniteQueryOptions<Page, Data = InfiniteData<P["output"], Page>>(
    opts: Defined<InfiniteOpts<P, Page, Data>, InfiniteData<P["output"], Page>>,
  ): Defined<PageResult<P, Page, Data, Skip>, InfiniteData<P["output"], Page>>;
  infiniteQueryOptions<Page, Data = InfiniteData<P["output"], Page>>(
    opts: InfiniteOpts<P, Page, Data>,
  ): PageResult<P, Page, Data, Skip>;
  infiniteQueryOptions<Page, Data = InfiniteData<P["output"], Page>>(
    opts: InfiniteOpts<P, Page, Data> | SkipToken,
  ): PageResult<P, Page, Data, SkipToken>;
}

interface AutoCodecOptions<P extends Procedure, Skip> {
  infiniteQueryOptions<
    Wire extends JsonValue,
    Data = InfiniteData<P["output"], AutoPageParam<P, Wire | null>>,
  >(
    opts: Defined<
      AutoCodecInfiniteOpts<P, Wire, Data>,
      InfiniteData<P["output"], AutoPageParam<P, Wire | null>>
    >,
  ): Defined<
    PageResult<P, AutoPageParam<P, Wire | null>, Data, Skip>,
    InfiniteData<P["output"], AutoPageParam<P, Wire | null>>
  >;
  infiniteQueryOptions<
    Wire extends JsonValue,
    Data = InfiniteData<P["output"], AutoPageParam<P, Wire | null>>,
  >(
    opts: AutoCodecInfiniteOpts<P, Wire, Data>,
  ): PageResult<P, AutoPageParam<P, Wire | null>, Data, Skip>;
  infiniteQueryOptions<
    Wire extends JsonValue,
    Data = InfiniteData<P["output"], AutoPageParam<P, Wire | null>>,
  >(
    opts: AutoCodecInfiniteOpts<P, Wire, Data> | SkipToken,
  ): PageResult<P, AutoPageParam<P, Wire | null>, Data, SkipToken>;
}

interface AutoJsonMethods<P extends Procedure, Skip> {
  /** Exact key matching declarative `infiniteQueryOptions()`. */
  infiniteQueryKey(...args: AutoJsonKeyArgs<P>): InfiniteKey<P, AutoJsonPage<P>>;
  infiniteQueryOptions(opts: SkipToken): SkippedInfiniteResult<P, AutoJsonPage<P>>;
  /** Declarative infinite query options (cursor, `initialPageParam`, and `getNextPageParam` inferred). */
  infiniteQueryOptions<Data = InfiniteData<P["output"], AutoJsonPage<P>>>(
    opts: Defined<AutoJsonInfiniteOpts<P, Data>, InfiniteData<P["output"], AutoJsonPage<P>>>,
  ): Defined<
    PageResult<P, AutoJsonPage<P>, Data, Skip>,
    InfiniteData<P["output"], AutoJsonPage<P>>
  >;
  infiniteQueryOptions<Data = InfiniteData<P["output"], AutoJsonPage<P>>>(
    ...args: AutoJsonArgs<P, Data>
  ): PageResult<P, AutoJsonPage<P>, Data, Skip>;
  infiniteQueryOptions<Data = InfiniteData<P["output"], AutoJsonPage<P>>>(
    opts: AutoJsonInfiniteOpts<P, Data> | SkipToken,
  ): PageResult<P, AutoJsonPage<P>, Data, SkipToken>;
}

type ManualInfiniteMethods<P extends Procedure, Skip> = PagerKeyMethod<P> &
  PartialKeyMethod<KeyArgs<P>> &
  SkipPagerOptions<P> &
  PagerOptions<P, Skip>;

type DeclarativeInfiniteMethods<P extends Procedure, Skip> = PagerKeyMethod<P> &
  (IsJsonCursor<P> extends true
    ? CodecKeyMethod<P> &
        (CanOmitAutoArgs<P> extends true
          ? unknown
          : PartialKeyMethod<DeclarativePartialKeyArgs<P>>) &
        AutoJsonMethods<P, Skip>
    : PartialKeyMethod<KeyArgs<P, { initialPageParam?: never; pagerKey?: never; cursor?: never }>> &
        CodecKeyMethod<P> &
        SkipPagerOptions<P>) &
  AutoCodecOptions<P, Skip> &
  PagerOptions<P, Skip>;

type QueryMethods<P extends Procedure, Skip> = ExactQueryUtils<P, Skip> &
  (HasCursor<P> extends true
    ? DeclarativeInfiniteMethods<P, Skip>
    : ManualInfiniteMethods<P, Skip>);

export type QueryProcedureUtils<P extends Procedure, B = unknown> = (HasCursor<P> extends true
  ? {
      /** Partial filter matching infinite queries for this procedure (cursor field omitted). */
      infiniteQueryFilter(opts?: AutoInfiniteFilterOpts<P>): QueryFilters;
    }
  : unknown) &
  QueryFilterUtils<P> &
  Callable<P, B, QueryMethods<P, SkipWhileIdle<P, B>>>;

interface MutationKeyUtils<P extends Procedure> extends ProcedureTypesBrand<P> {
  /** Mutation filters include the projected public IDs declared by this mutation. */
  mutationKey(): RspcMutationKey;
}

interface MutationMethods<P extends Procedure> {
  /**
   * Build TanStack Query v5 options for `useMutation`. The variables are the procedure input:
   * `mutate({ name })`. While the view is idle on context, calls reject without being sent.
   */
  mutationOptions<TContext = unknown>(
    opts?: RspcMutationInputOptions<
      P["output"],
      P["error"],
      MutationVariables<P["input"]>,
      TContext,
      ProcMiddlewareError<P>
    >,
  ): RspcMutationOptionsResult<
    P["output"],
    P["error"],
    MutationVariables<P["input"]>,
    TContext,
    ProcMiddlewareError<P>
  >;
}

export type MutationProcedureUtils<P extends Procedure, B = unknown> = MutationKeyUtils<P> &
  Callable<P, B, MutationMethods<P>>;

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
  reducerKey?: never;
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
  /** Stable cache identity for this reducer, including its configuration and seed. */
  reducerKey: string;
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
  InputOptionField<P["input"]>;

type ReducerOpts<P extends Procedure, Acc, Data> = RspcStreamedReducerQueryOptions<
  P["output"],
  Acc,
  P["error"],
  Data,
  StreamKey<P, Acc>,
  ProcMiddlewareError<P>
> &
  InputOptionField<P["input"]>;

type StreamResult<P extends Procedure, Data, Acc = P["output"][], Skip = never> = QueryResult<
  QueryBase<Acc, P["error"], Data, StreamKey<P, Acc>, ProcMiddlewareError<P>>,
  StreamKey<P, Acc>,
  QueryFunction<Acc, StreamKey<P, Acc>> | Skip
>;

interface SubscriptionKeys<P extends Procedure> {
  /** Deterministic identity for hashing in effects, including context IDs. */
  subscriptionKey(...args: KeyArgs<P>): RspcSubscriptionKey;
  /** Default array history. For a custom reduction use its options.queryKey. */
  streamedQueryKey(...args: KeyArgs<P, { reducerKey?: never }>): StreamKey<P, P["output"][]>;
}

/** The part of a subscription procedure's utils that `useSubscription` and `createSubscription` need. */
export interface SubscriptionCalls<P extends Procedure>
  extends SubscriptionKeys<P>, ProcedureTypesBrand<P> {
  /**
   * Subscribe over SSE. Passing `skipToken`, or using a view idle on context, returns a no-op
   * handle without connecting.
   */
  subscribe(
    ...args: CallArgs<
      P,
      | (ResumeGated<P, SubscriptionOptions<P["output"], P["error"], ProcMiddlewareError<P>>> &
          InputOptionField<P["input"]>)
      | SkipToken
    >
  ): Unsubscribable;
}

interface StreamedQueryMethods<P extends Procedure, Skip> {
  /** Accumulate items into an array, or fold them with a named reducer. */
  streamedQueryOptions(opts: SkipToken): SkippedStreamResult<P>;
  streamedQueryOptions<Acc, Data = Acc>(
    opts: ReducerOpts<P, Acc, Data>,
  ): StreamResult<P, Data, Acc, Skip>;
  streamedQueryOptions<Data = P["output"][]>(
    ...args: CallArgs<P, StreamOpts<P, Data>>
  ): StreamResult<P, Data, P["output"][], Skip>;
  streamedQueryOptions<Acc, Data = Acc>(
    opts: ReducerOpts<P, Acc, Data> | SkipToken,
  ): StreamResult<P, Data, Acc, SkipToken>;
  streamedQueryOptions<Data = P["output"][]>(
    opts: StreamOpts<P, Data> | SkipToken,
  ): StreamResult<P, Data, P["output"][], SkipToken>;
}

/** Subscribing and streamed queries require `subscriptions: subscriptions()` from `@rspc/client/sse`. */
export type SubscriptionProcedureUtils<
  P extends Procedure,
  B = unknown,
  Sub extends boolean = true,
> = NamespaceUtils &
  ProcedureTypesBrand<P> &
  (Sub extends true
    ? Callable<
        P,
        B,
        // Keep the interface whole, so that hooks can infer `P` from it.
        SubscriptionCalls<P> & StreamedQueryMethods<P, SkipWhileIdle<P, B>>
      >
    : Callable<P, B, SubscriptionKeys<P>> &
        Record<"subscribe" | "streamedQueryOptions", (error: SubscriptionsRequired) => never>);

export interface NamespaceUtils {
  /**
   * Filter matching the queries under this path that belong to the view: entries of another
   * identity are left out, public entries are included. Filters of the root view match everyone.
   */
  pathFilter(filters?: OmitKeyof<QueryFilters, "queryKey">): QueryFilters;
}

export type ProcedureUtils<
  P extends Procedure,
  B = unknown,
  Sub extends boolean = true,
> = P["kind"] extends "query"
  ? QueryProcedureUtils<P, B>
  : P["kind"] extends "mutation"
    ? MutationProcedureUtils<P, B>
    : P["kind"] extends "subscription"
      ? SubscriptionProcedureUtils<P, B, Sub>
      : never;

interface UtilsView<P extends Procedures, Sub extends boolean> extends ViewType {
  readonly view: TanstackQueryUtils<P, this["bindings"], Sub>;
}

export type TanstackQueryUtils<
  P extends Procedures,
  B = unknown,
  Sub extends boolean = true,
> = ContextBindable<P, B, UtilsView<P, Sub>> &
  NamespaceUtils & {
    [K in keyof P]: P[K] extends Procedure
      ? ProcedureUtils<P[K], B, Sub>
      : P[K] extends Procedures
        ? TanstackQueryUtils<P[K], B, Sub>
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
  | (ResumeGated<
      P,
      Omit<SubscriptionOptions<P["output"], P["error"], ProcMiddlewareError<P>>, "signal">
    > &
      InputOptionField<P["input"]> & {
        /**
         * By default retry connection loss and Unavailable with jittered backoff.
         * Set false to disable, or supply a policy for errors and clean completion (null).
         * Return a delay in ms, `{ delay, lastEventId }`, or false to stop. Attempts start at
         * zero and reset after a healthy connection stays open for 30 seconds. Resumable
         * subscriptions automatically send the last committed event ID on reconnect.
         */
        reconnect?: Reconnect<ProcedureTypes<P>["error"]>;
      })
  | SkipToken
>;

export interface CreateTanstackQueryUtilsOptions {
  /**
   * Inject the causal freshness & single-flight engine created by `freshness()` from
   * `@rspc/tanstack-query/freshness`.
   *
   * Required when your generated bindings declare freshness or single-flight metadata;
   * pass `false` to explicitly opt into conservative plain-tier invalidation instead.
   */
  freshness?: FreshnessEngine | false | undefined;
  /**
   * Enable `mutationOptions({ optimistic })` with the engine created by `optimistic()` from
   * `@rspc/tanstack-query/optimistic`.
   */
  optimistic?: OptimisticEngine | undefined;
  /**
   * Leading key segments prepended to every generated key.
   * Defaults to `["rspc"]` so root `pathFilter()` only matches rspc queries
   * and never invalidates unrelated queries in a shared `QueryClient`.
   */
  baseKey?: readonly unknown[] | undefined;
}
