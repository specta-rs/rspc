import type {
  CallOptions,
  ContextField,
  CursorDescriptor,
  inferProcedureMiddlewareError,
  MutationRefresh,
  Procedure,
  Procedures,
  ResumeGated,
  RspcError,
  RspcMutationError,
  SubscriptionOptions,
  SubscriptionsRequired,
  Unsubscribable,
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

import type { FreshnessEngine } from "./engine";
import type {
  RspcInfiniteQueryKey,
  RspcMutationKey,
  RspcPathKey,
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

/** Per-call rspc options forwarded to `@rspc/client` (signal and context are supplied directly). */
export type RspcCallOptions = Omit<CallOptions, "signal" | "context" | "contextHeaders">;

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

type IsOptionalInput<I> = [I] extends [null] ? true : null extends I ? true : false;

type CallFields<P extends Procedure, B = unknown> = InputOptionField<P["input"]> &
  ContextField<P, B>;

type CallArgs<P extends Procedure, B, Options> =
  ContextField<P, B> extends { context: unknown }
    ? [opts: Options]
    : IsOptionalInput<P["input"]> extends true
      ? [opts?: Options]
      : [opts: Options];

// Without context, key helpers also accept partial filters for required inputs.
type KeyArgs<P extends Procedure, B, Filters = unknown> =
  ContextField<P, B> extends { context: unknown }
    ? [opts: CallFields<P, B> & Filters]
    : [opts?: { input?: P["input"] | undefined } & ContextField<P, B> & Filters];

type MutationFields<P extends Procedure, B = unknown> = {
  [K in keyof CallFields<P, B>]: CallFields<P, B>[K];
};

type MutationVariables<P extends Procedure, B = unknown> =
  ContextField<P, B> extends { context: unknown }
    ? MutationFields<P, B>
    : IsOptionalInput<P["input"]> extends true
      ? MutationFields<P, B> | void
      : MutationFields<P, B>;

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
  RspcOptionExtension;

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
> = InfiniteBase<Out, Err, Data, Page, Key, M> & RspcOptionExtension & Pager<Input, Page>;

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

type AutoInfiniteBase<P extends Procedure, B, Page, Data> = Omit<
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
  RspcOptionExtension &
  CursorFilterInput<P> &
  ContextField<P, B> &
  CursorInitialParamField<P, Page> & {
    getNextPageParam?: GetNextPageParamFunction<AutoPageParam<P, Page>, P["output"]> | undefined;
    getPreviousPageParam?:
      | GetPreviousPageParamFunction<AutoPageParam<P, Page>, P["output"]>
      | undefined;
    pagerKey?: string | undefined;
  };

type AutoJsonInfiniteOpts<P extends Procedure, B, Data> = AutoInfiniteBase<
  P,
  B,
  CursorDecodedVal<P> | null,
  Data
> & { cursor?: never };

type AutoCodecInfiniteOpts<P extends Procedure, B, Wire extends JsonValue, Data> = AutoInfiniteBase<
  P,
  B,
  Wire | null,
  Data
> & {
  /** Encode/decode non-JSON cursors (e.g. `u64` for `bigint`) so TanStack `pageParams` stay JSON-safe. */
  cursor: WireCodec<CursorDecodedVal<P>, Wire>;
};

type CanOmitAutoArgs<P extends Procedure, B> =
  ContextField<P, B> extends { context: unknown }
    ? false
    : CursorInitialMode<P> extends "required"
      ? false
      : [RequiredKeys<Omit<P["input"], CursorField<P>>>] extends [never]
        ? true
        : false;

type AutoJsonArgs<P extends Procedure, B, Data> =
  CanOmitAutoArgs<P, B> extends true
    ? [opts?: AutoJsonInfiniteOpts<P, B, Data>]
    : [opts: AutoJsonInfiniteOpts<P, B, Data>];

type AutoKeyBase<P extends Procedure, B, Page> = CursorFilterInput<P> &
  ContextField<P, B> &
  CursorInitialParamField<P, Page> & { pagerKey?: string | undefined };

type AutoJsonKeyOpts<P extends Procedure, B> = AutoKeyBase<P, B, CursorDecodedVal<P> | null> & {
  cursor?: never;
};

type AutoCodecKeyOpts<P extends Procedure, B, Wire extends JsonValue> = AutoKeyBase<
  P,
  B,
  Wire | null
> & { cursor: WireCodec<CursorDecodedVal<P>, Wire> };

type AutoJsonKeyArgs<P extends Procedure, B> =
  CanOmitAutoArgs<P, B> extends true
    ? [opts?: AutoJsonKeyOpts<P, B>]
    : [opts: AutoJsonKeyOpts<P, B>];

// ---- End declarative pagination helpers ----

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
  RspcOptionExtension;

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

type QueryOpts<P extends Procedure, B, Data> = RspcUndefinedInitialDataQueryOptions<
  P["output"],
  P["error"],
  Data,
  ProcedureKey<P>,
  ProcMiddlewareError<P>
> &
  CallFields<P, B>;

type InfiniteOpts<P extends Procedure, B, Page, Data> = RspcInfiniteQueryInputOptions<
  P["input"],
  P["output"],
  P["error"],
  Data,
  Page,
  InfiniteKey<P, Page>,
  ProcMiddlewareError<P>
> &
  ContextField<P, B>;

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

type AutoJsonPage<P extends Procedure> = AutoPageParam<P, CursorDecodedVal<P> | null>;

type AutoInfiniteFilterOpts<P extends Procedure, B> = {
  input?: Omit<P["input"], CursorField<P>> | undefined;
} & Partial<ContextField<P, B>> &
  OmitKeyof<QueryFilters, "queryKey">;

type DeclarativePartialOpts<P extends Procedure, B> = ContextField<P, B> & {
  input?: (CursorInitialMode<P> extends "required" ? CursorFilters<P> : never) | undefined;
  initialPageParam?: never;
  pagerKey?: never;
  cursor?: never;
};

type DeclarativePartialKeyArgs<P extends Procedure, B> =
  ContextField<P, B> extends { context: unknown }
    ? [opts: DeclarativePartialOpts<P, B>]
    : [opts?: DeclarativePartialOpts<P, B>];

interface BaseQueryUtils<P extends Procedure, B = unknown>
  extends NamespaceUtils, ProcedureTypesBrand<P> {
  /** Tagged keys use only context IDs, never the wire value. */
  queryKey(...args: KeyArgs<P, B>): ProcedureKey<P>;
  /** Pass `exact: true` to avoid partial matching on nested object fields. */
  queryFilter(
    ...args: KeyArgs<P, B, OmitKeyof<QueryFilters, "queryKey">>
  ): QueryFilters<ProcedureKey<P>>;

  /** A possible skipToken excludes suspense. Defined initial data keeps data required. */
  queryOptions<Data = P["output"]>(opts: SkipToken): ReadResult<P, Data, SkipToken>;
  queryOptions<Data = P["output"]>(
    opts: Defined<QueryOpts<P, B, Data>, P["output"]>,
  ): Defined<ReadResult<P, Data>, P["output"]>;
  queryOptions<Data = P["output"]>(
    ...args: CallArgs<P, B, QueryOpts<P, B, Data>>
  ): ReadResult<P, Data>;
  queryOptions<Data = P["output"]>(
    opts: QueryOpts<P, B, Data> | SkipToken,
  ): ReadResult<P, Data, SkipToken>;
}

// Overload order matters: intersected signatures resolve left to right, and `ReturnType`
// reads the last `infiniteQueryKey` signature, so the branded exact key always comes last.
type InfiniteFilterMethod<P extends Procedure, B> = {
  /** Partial filter matching infinite queries for this procedure across pagers. */
  infiniteQueryFilter(...args: KeyArgs<P, B, OmitKeyof<QueryFilters, "queryKey">>): QueryFilters;
};

type PagerKeyMethod<P extends Procedure, B> = {
  /** Exact key, with the same page builder and initial parameter as the options. */
  infiniteQueryKey<Page>(opts: ContextField<P, B> & Pager<P["input"], Page>): InfiniteKey<P, Page>;
};

type PartialKeyMethod<Args extends unknown[]> = {
  /** Partial key for matching across pagers. */
  infiniteQueryKey(...args: Args): RspcInfiniteQueryKey;
};

type CodecKeyMethod<P extends Procedure, B> = {
  /** Exact key for a declarative cursor with a wire codec. */
  infiniteQueryKey<Wire extends JsonValue>(
    opts: AutoCodecKeyOpts<P, B, Wire>,
  ): InfiniteKey<P, AutoPageParam<P, Wire | null>>;
};

type SkipPagerOptions<P extends Procedure> = {
  infiniteQueryOptions<Page = unknown, Data = InfiniteData<P["output"], Page>>(
    opts: SkipToken,
  ): PageResult<P, Page, Data, SkipToken>;
};

interface PagerOptions<P extends Procedure, B> {
  infiniteQueryOptions<Page, Data = InfiniteData<P["output"], Page>>(
    opts: Defined<InfiniteOpts<P, B, Page, Data>, InfiniteData<P["output"], Page>>,
  ): Defined<PageResult<P, Page, Data>, InfiniteData<P["output"], Page>>;
  infiniteQueryOptions<Page, Data = InfiniteData<P["output"], Page>>(
    opts: InfiniteOpts<P, B, Page, Data>,
  ): PageResult<P, Page, Data>;
  infiniteQueryOptions<Page, Data = InfiniteData<P["output"], Page>>(
    opts: InfiniteOpts<P, B, Page, Data> | SkipToken,
  ): PageResult<P, Page, Data, SkipToken>;
}

interface AutoCodecOptions<P extends Procedure, B> {
  infiniteQueryOptions<
    Wire extends JsonValue,
    Data = InfiniteData<P["output"], AutoPageParam<P, Wire | null>>,
  >(
    opts: Defined<
      AutoCodecInfiniteOpts<P, B, Wire, Data>,
      InfiniteData<P["output"], AutoPageParam<P, Wire | null>>
    >,
  ): Defined<
    PageResult<P, AutoPageParam<P, Wire | null>, Data>,
    InfiniteData<P["output"], AutoPageParam<P, Wire | null>>
  >;
  infiniteQueryOptions<
    Wire extends JsonValue,
    Data = InfiniteData<P["output"], AutoPageParam<P, Wire | null>>,
  >(
    opts: AutoCodecInfiniteOpts<P, B, Wire, Data>,
  ): PageResult<P, AutoPageParam<P, Wire | null>, Data>;
  infiniteQueryOptions<
    Wire extends JsonValue,
    Data = InfiniteData<P["output"], AutoPageParam<P, Wire | null>>,
  >(
    opts: AutoCodecInfiniteOpts<P, B, Wire, Data> | SkipToken,
  ): PageResult<P, AutoPageParam<P, Wire | null>, Data, SkipToken>;
}

interface AutoJsonMethods<P extends Procedure, B> {
  /** Exact key matching declarative `infiniteQueryOptions()`. */
  infiniteQueryKey(...args: AutoJsonKeyArgs<P, B>): InfiniteKey<P, AutoJsonPage<P>>;
  infiniteQueryOptions<Data = InfiniteData<P["output"], AutoJsonPage<P>>>(
    opts: SkipToken,
  ): PageResult<P, AutoJsonPage<P>, Data, SkipToken>;
  /** Declarative infinite query options (cursor, `initialPageParam`, and `getNextPageParam` inferred). */
  infiniteQueryOptions<Data = InfiniteData<P["output"], AutoJsonPage<P>>>(
    opts: Defined<AutoJsonInfiniteOpts<P, B, Data>, InfiniteData<P["output"], AutoJsonPage<P>>>,
  ): Defined<PageResult<P, AutoJsonPage<P>, Data>, InfiniteData<P["output"], AutoJsonPage<P>>>;
  infiniteQueryOptions<Data = InfiniteData<P["output"], AutoJsonPage<P>>>(
    ...args: AutoJsonArgs<P, B, Data>
  ): PageResult<P, AutoJsonPage<P>, Data>;
  infiniteQueryOptions<Data = InfiniteData<P["output"], AutoJsonPage<P>>>(
    opts: AutoJsonInfiniteOpts<P, B, Data> | SkipToken,
  ): PageResult<P, AutoJsonPage<P>, Data, SkipToken>;
}

type ManualInfiniteMethods<P extends Procedure, B> = InfiniteFilterMethod<P, B> &
  PagerKeyMethod<P, B> &
  PartialKeyMethod<KeyArgs<P, B>> &
  SkipPagerOptions<P> &
  PagerOptions<P, B>;

type DeclarativeInfiniteMethods<P extends Procedure, B> = {
  /** Partial filter matching infinite queries for this procedure (cursor field omitted). */
  infiniteQueryFilter(opts?: AutoInfiniteFilterOpts<P, B>): QueryFilters;
} & InfiniteFilterMethod<P, B> &
  PagerKeyMethod<P, B> &
  (IsJsonCursor<P> extends true
    ? CodecKeyMethod<P, B> &
        (CanOmitAutoArgs<P, B> extends true
          ? unknown
          : PartialKeyMethod<DeclarativePartialKeyArgs<P, B>>) &
        AutoJsonMethods<P, B>
    : PartialKeyMethod<
        KeyArgs<P, B, { initialPageParam?: never; pagerKey?: never; cursor?: never }>
      > &
        CodecKeyMethod<P, B> &
        SkipPagerOptions<P>) &
  AutoCodecOptions<P, B> &
  PagerOptions<P, B>;

export type QueryProcedureUtils<P extends Procedure, B = unknown> = BaseQueryUtils<P, B> &
  (HasCursor<P> extends true ? DeclarativeInfiniteMethods<P, B> : ManualInfiniteMethods<P, B>);

interface MutationUtils<P extends Procedure, B = unknown> extends ProcedureTypesBrand<P> {
  /** Path prefix key for this procedure. */
  pathKey(): RspcPathKey;
  /** Mutation filters include all public IDs bound to the issuing client view. */
  mutationKey(): RspcMutationKey;
  /**
   * Build TanStack Query v5 options for `useMutation`.
   * Provide missing context or override bound providers via `mutate({ input, context })`.
   */
  mutationOptions<TContext = unknown>(
    opts?: RspcMutationInputOptions<
      P["output"],
      P["error"],
      MutationVariables<P, B>,
      TContext,
      ProcMiddlewareError<P>
    > & {
      context?: never;
      /**
       * Result offers: after the write, run each query with one scalar of the result as its
       * input and publish it into the cache if that key is absent. Needs `freshness({ singleFlight })`
       * and `@tanstack/query-core` exposing `mutationId` on `MutationFunctionContext`.
       */
      refresh?:
        | readonly (MutationRefresh<P>[number] & { readonly from: readonly string[] })[]
        | undefined;
    },
  ): RspcMutationOptionsResult<
    P["output"],
    P["error"],
    MutationVariables<P, B>,
    TContext,
    ProcMiddlewareError<P>
  >;
}

export type MutationProcedureUtils<P extends Procedure, B = unknown> = MutationUtils<P, B>;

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

type StreamOpts<P extends Procedure, B, Data> = RspcStreamedDefaultQueryOptions<
  P["output"][],
  P["error"],
  Data,
  StreamKey<P, P["output"][]>,
  ProcMiddlewareError<P>
> &
  CallFields<P, B>;

type ReducerOpts<P extends Procedure, B, Acc, Data> = RspcStreamedReducerQueryOptions<
  P["output"],
  Acc,
  P["error"],
  Data,
  StreamKey<P, Acc>,
  ProcMiddlewareError<P>
> &
  CallFields<P, B>;

type StreamResult<P extends Procedure, Data, Acc = P["output"][], Skip = never> = QueryResult<
  QueryBase<Acc, P["error"], Data, StreamKey<P, Acc>, ProcMiddlewareError<P>>,
  StreamKey<P, Acc>,
  QueryFunction<Acc, StreamKey<P, Acc>> | Skip
>;

interface SubscriptionUtils<P extends Procedure, B = unknown> extends ProcedureTypesBrand<P> {
  /** Path prefix key for this procedure. */
  pathKey(): RspcPathKey;
  /** Deterministic identity for hashing in effects, including context IDs. */
  subscriptionKey(...args: KeyArgs<P, B>): RspcSubscriptionKey;
  /** Default array history. For a custom reduction use its options.queryKey. */
  streamedQueryKey(...args: KeyArgs<P, B, { reducerKey?: never }>): StreamKey<P, P["output"][]>;

  /** Subscribe over SSE; passing `skipToken` returns a no-op handle without connecting. */
  subscribe(
    ...args: CallArgs<
      P,
      B,
      | (ResumeGated<
          P,
          Omit<
            SubscriptionOptions<P["output"], P["error"], ProcMiddlewareError<P>>,
            "context" | "contextHeaders"
          >
        > &
          CallFields<P, B>)
      | SkipToken
    >
  ): Unsubscribable;

  /** Accumulate items into an array, or fold them with a named reducer. */
  streamedQueryOptions<Data = P["output"][]>(
    opts: SkipToken,
  ): StreamResult<P, Data, P["output"][], SkipToken>;
  streamedQueryOptions<Acc, Data = Acc>(
    opts: ReducerOpts<P, B, Acc, Data>,
  ): StreamResult<P, Data, Acc>;
  streamedQueryOptions<Data = P["output"][]>(
    ...args: CallArgs<P, B, StreamOpts<P, B, Data>>
  ): StreamResult<P, Data>;
  streamedQueryOptions<Acc, Data = Acc>(
    opts: ReducerOpts<P, B, Acc, Data> | SkipToken,
  ): StreamResult<P, Data, Acc, SkipToken>;
  streamedQueryOptions<Data = P["output"][]>(
    opts: StreamOpts<P, B, Data> | SkipToken,
  ): StreamResult<P, Data, P["output"][], SkipToken>;
}

/** Subscribing and streamed queries require `subscriptions: subscriptions()` from `@rspc/client/sse`. */
type UnarySubscriptionUtils<P extends Procedure, B> = Omit<
  SubscriptionUtils<P, B>,
  "subscribe" | "streamedQueryOptions"
> &
  Record<"subscribe" | "streamedQueryOptions", (error: SubscriptionsRequired) => never>;

export type SubscriptionProcedureUtils<
  P extends Procedure,
  B = unknown,
  Sub extends boolean = true,
> = Sub extends true ? SubscriptionUtils<P, B> : UnarySubscriptionUtils<P, B>;

export interface NamespaceUtils {
  /** Path prefix key matching all rspc queries under this router namespace. */
  pathKey(): RspcPathKey;
  /** Filter object matching all rspc queries under this router namespace. */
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

export type TanstackQueryUtils<
  P extends Procedures,
  B = unknown,
  Sub extends boolean = true,
> = NamespaceUtils & {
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
export type SubscribeArgs<P extends Procedure, B = unknown> = CallArgs<
  P,
  B,
  | (ResumeGated<
      P,
      Omit<
        SubscriptionOptions<P["output"], P["error"], ProcMiddlewareError<P>>,
        "context" | "contextHeaders" | "signal"
      >
    > &
      CallFields<P, B> & {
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
   * Leading key segments prepended to every generated key.
   * Defaults to `["rspc"]` so root `pathFilter()` only matches rspc queries
   * and never invalidates unrelated queries in a shared `QueryClient`.
   */
  baseKey?: readonly unknown[] | undefined;
}
