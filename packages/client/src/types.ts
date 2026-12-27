import type { ContextProvider, TransportContext } from "./context";
import type { RspcError } from "./error";
import type { HttpCapability } from "./http-kit";

export type ProcedureKind = "query" | "mutation" | "subscription";

export interface CursorDescriptor {
  readonly field: string;
  readonly next: readonly string[];
  readonly previous?: readonly string[] | undefined;
  readonly initial: "null" | "omit" | "required";
  readonly nextOptional: boolean;
}

export type CursorEntry = readonly [path: readonly string[], cursor: CursorDescriptor];

export interface RuntimeFeatures {
  readonly freshness?: boolean | undefined;
}

export type Procedure = {
  kind: ProcedureKind;
  input: unknown;
  output: unknown;
  error: unknown;
  /** Call context by key. An optional key (`?:`) accepts `null` to call anonymously. */
  context?: { readonly [key: string]: "secret" | "public" | undefined };
  middlewareError?: unknown;
  cursor?: CursorDescriptor;
  /** Present when a subscription yields `Tracked<T>` items and accepts `Last-Event-ID`. */
  resumable?: true;
};

/** Allow `lastEventId` and `onEventId` in `Options` only on procedures declared resumable. */
export type ResumeGated<P extends Procedure, Options> = P extends { resumable: true }
  ? Options
  : Omit<Options, "lastEventId" | "onEventId"> & { lastEventId?: never; onEventId?: never };

export type Procedures = {
  [K in string]: Procedure | Procedures;
};

export type Unsubscribable = {
  unsubscribe: () => void;
};

/**
 * Structural headers representation that does not require `lib.dom.d.ts`,
 * so Node-only and edge runtimes typecheck cleanly with `skipLibCheck: false`.
 */
export type HeadersRecord =
  | Record<string, string>
  | [string, string][]
  | { forEach(callbackfn: (value: string, key: string) => void): void };

export type RequestCredentialsMode = "include" | "omit" | "same-origin";

export interface FetchRequestInit {
  method?: string;
  headers?: Headers;
  body?: string;
  signal?: AbortSignal;
  credentials?: RequestCredentialsMode;
}

export type FetchLike = (input: string, init?: FetchRequestInit) => Promise<Response>;

export type HeadersInput = HeadersRecord | (() => HeadersRecord | Promise<HeadersRecord>);

export interface CallOptions {
  signal?: AbortSignal | undefined;
  headers?: HeadersRecord | undefined;
  /** Override the HTTP method for queries or subscriptions (mutations always use POST). */
  method?: "GET" | "POST" | undefined;
}

/** Added by the client from the bindings of the calling view. */
export interface TransportCall {
  readonly context?: TransportContext | undefined;
}

/** Options for freshness-aware query calls supporting conditional `X-Rspc-Etag`. */
export interface FreshQueryOptions extends CallOptions {
  /** Optional cached ETag sent via `X-Rspc-Etag` on conditional queries. */
  etag?: string | undefined;
}

/** Freshness metadata returned alongside a query result (`fresh`). */
export interface QueryFreshness {
  readonly scope?: string | undefined;
  readonly rev?: string | undefined;
  readonly tags: readonly string[];
  readonly etag: string;
  readonly maxAgeMs?: number | undefined;
}

/** Change metadata emitted by a committed mutation (`change`) or an in-router `change_feed()` subscription. */
export interface ChangeEvent {
  readonly scope?: string | undefined;
  readonly from?: string | undefined;
  readonly rev?: string | undefined;
  readonly tags: readonly string[];
  readonly evict: readonly string[];
}

/** Discriminated result of a freshness-aware query, supporting conditional `unchanged: true`. */
export type QueryResult<T = unknown> =
  | {
      readonly data: T;
      readonly unchanged?: false | undefined;
      readonly fresh?: QueryFreshness | undefined;
    }
  | {
      readonly unchanged: true;
      readonly fresh?: QueryFreshness | undefined;
    };

/** One page slot inside a cursor-chained infinite SFM refresh entry. */
export type InfiniteRefreshPage<T = unknown> =
  | { readonly unchanged: true; readonly etag: string }
  | { readonly unchanged?: false; readonly data: T; readonly etag: string };

/** One refreshed slot returned inline alongside a mutation. */
export interface RefreshedEntry<T = unknown> {
  readonly index: number;
  readonly data?: T;
  readonly unchanged?: boolean | undefined;
  readonly fresh?: QueryFreshness | undefined;
  readonly pages?: readonly InfiniteRefreshPage<T>[] | undefined;
}

export interface RefreshRequest {
  readonly path: readonly string[];
  readonly input: unknown;
  readonly etag?: string | undefined;
  readonly tags?: readonly string[] | undefined;
  readonly pages?: number | undefined;
  readonly etags?: readonly (string | null)[] | undefined;
}

export interface SingleFlightOptions {
  /** Maximum distinct query inputs sent to the server (protocol ceiling 32). */
  maxCandidates?: number | undefined;
  /** Total optional read time after the write. Cannot extend the server deadline. */
  timeoutMs?: number | undefined;
  /** Request at most this many matching reads. Zero skips all offers. */
  maxReads?: number | undefined;
  /** Maximum cursor-chained pages offered inline per paginated infinite query (default 5). */
  maxInfinitePages?: number | undefined;
}

export interface MutationCallOptions extends CallOptions, SingleFlightOptions {
  /** Queries to refresh inline. */
  refresh?: readonly RefreshRequest[];
}

export interface MutationResult<T = unknown> {
  readonly data: T;
  readonly refreshed: readonly RefreshedEntry[];
  readonly change?: ChangeEvent | undefined;
}

export interface SingleFlight {
  readonly queries: readonly (readonly string[])[];
  readonly mutations: readonly (readonly string[])[];
  /** Only explicit entries may bypass overlap tracking. */
  readonly nonInvalidatingMutations?: readonly (readonly string[])[];
}

export interface QueryFreshnessDescriptor {
  readonly path: readonly string[];
  readonly reads: readonly string[];
  readonly paginated?: boolean | undefined;
  readonly maxAgeMs?: number | undefined;
}

/** Generated static freshness metadata exported under `rpc.freshness`. */
export interface FreshnessMetadata {
  readonly queries: readonly QueryFreshnessDescriptor[];
}

export type ChangeFeedEvent =
  | { readonly type: "ready"; readonly scope: string; readonly rev: string }
  | { readonly type: "change"; readonly event: ChangeEvent }
  | { readonly type: "resync"; readonly scope: string; readonly rev: string };

/**
 * Wire shape yielded by an in-router `rspc::freshness::change_feed()` subscription
 * (accepts both Specta-generated bindings and normalized `ChangeFeedEvent` values).
 */
export type ChangeFeedWireEvent =
  | { readonly type: "ready"; readonly scope: string; readonly rev: string }
  | {
      readonly type: "change";
      readonly event: {
        readonly scope?: string | null | undefined;
        readonly from?: string | null | undefined;
        readonly rev?: string | null | undefined;
        readonly tags?: readonly string[] | undefined;
        readonly evict?: readonly string[] | undefined;
      };
    }
  | { readonly type: "resync"; readonly scope: string; readonly rev: string };

export interface HttpSubscriptionOptions {
  /** Default HTTP method for subscriptions. Defaults to `"GET"` (CLIENT-01). */
  method?: "GET" | "POST" | undefined;
  /** Maximum buffered SSE frame size in characters before aborting (default: 16 MiB). */
  maxSseBufferSize?: number | undefined;
}

export interface SubscriptionObserver<TValue, TError, TMiddlewareError = never> {
  onStarted: () => void;
  onData: (value: TValue) => void;
  onError: (err: RspcError<TError, TMiddlewareError>) => void;
  onComplete: () => void;
}

/** Resume position for a subscription whose procedure yields tracked items. */
export interface ResumeOptions {
  /** Ask the server to resume after this event ID (`Last-Event-ID`). */
  lastEventId?: string | undefined;
}

export interface SubscriptionOptions<TValue, TError, TMiddlewareError = never>
  extends
    Partial<SubscriptionObserver<TValue, TError, TMiddlewareError>>,
    CallOptions,
    ResumeOptions {
  /**
   * Called with the validated event ID of a tracked item immediately after `onData` returns
   * without throwing and while the stream remains open. Never called for untracked items,
   * codec-rejected values, malformed frames, or terminal frames.
   */
  onEventId?: ((id: string) => void) | undefined;
}

export interface IterateOptions extends CallOptions, ResumeOptions {
  /** Maximum undelivered items from a push transport (default 1024). */
  capacity?: number | undefined;
}

export interface SubscriptionIterator<T> extends AsyncIterableIterator<T, void> {
  return(): Promise<IteratorReturnResult<void>>;
}

export interface TransportSubscriptionOptions
  extends SubscriptionOptions<unknown, unknown, unknown>, TransportCall {
  /** Pull transports await this after each item before parsing or reading more. */
  waitForDemand?(): Promise<void>;
}

export interface Transport {
  query(
    path: readonly string[],
    input: unknown,
    opts?: CallOptions & TransportCall,
  ): Promise<unknown>;
  /** Optional freshness-aware query returning `{ data, fresh }` or `{ unchanged: true, fresh }`. */
  queryFresh?(
    path: readonly string[],
    input: unknown,
    opts?: FreshQueryOptions & TransportCall,
  ): Promise<QueryResult>;
  mutation(
    path: readonly string[],
    input: unknown,
    opts?: MutationCallOptions & TransportCall,
  ): Promise<MutationResult>;
  /** Optional subscription capability (on HTTP, attach `subscriptions()` from `@rspc/client/sse`). */
  subscription?(
    path: readonly string[],
    input: unknown,
    opts?: TransportSubscriptionOptions,
  ): Unsubscribable;
}

export type SubscriptionCapableTransport = Transport & {
  subscription: NonNullable<Transport["subscription"]>;
};

type IsWideProcedures<P> = string extends keyof P ? true : false;

export type HasSubscriptions<P extends Procedures> =
  IsWideProcedures<P> extends true
    ? false
    : {
          [K in keyof P]: P[K] extends Procedure
            ? P[K]["kind"] extends "subscription"
              ? true
              : never
            : P[K] extends Procedures
              ? HasSubscriptions<P[K]> extends true
                ? true
                : never
              : never;
        }[keyof P & string] extends never
      ? false
      : true;

declare const subscriptionsRequired: unique symbol;

/** Branded compile-time error marker shown when calling subscription APIs on a unary-only client. */
export type SubscriptionsRequired = {
  readonly [subscriptionsRequired]: 'This transport does not support subscriptions. Configure `subscriptions: subscriptions()` from "@rspc/client/sse".';
};

export interface HttpTransportOptions<
  TSub extends HttpCapability<NonNullable<Transport["subscription"]>> | undefined =
    | HttpCapability<NonNullable<Transport["subscription"]>>
    | undefined,
> {
  /** Trim optional offers to a known intermediary limit, in UTF-8 bytes. */
  maxRequestBytes?: number;
  /** Base URL where the rspc endpoint is mounted, e.g. "/rspc" or "https://api.example.com/rspc". */
  url: string;
  /** Custom fetch implementation. Defaults to `globalThis.fetch`, looked up on each call (CLIENT-11). */
  fetch?: FetchLike | undefined;
  /** Static or dynamic headers (sync or async) sent on every request. */
  headers?: HeadersInput | undefined;
  /** Default HTTP method for queries. Defaults to `"GET"` (CLIENT-01). */
  queryMethod?: "GET" | "POST" | undefined;
  /** Credentials mode forwarded to `fetch` (e.g. `"include"` or `"same-origin"`). */
  credentials?: RequestCredentialsMode | undefined;
  /** Opt into SSE subscriptions (including in-router `change_feed()` procedures) via `subscriptions()` from `@rspc/client/sse`. */
  subscriptions?: TSub;
}

export type inferProcedureInput<P extends Procedure> = P["input"];
export type inferProcedureOutput<P extends Procedure> = P["output"];
export type inferProcedureError<P extends Procedure> = P["error"];
export type inferProcedureMiddlewareError<P extends Procedure> = "middlewareError" extends keyof P
  ? Exclude<P["middlewareError"], undefined>
  : never;
/** Declared context by key: `{ session: "secret"; tenant?: "public" }`. */
export type inferProcedureContext<P extends { context?: unknown }> = "context" extends keyof P
  ? Exclude<P["context"], undefined>
  : {};

declare const routeContext: unique symbol;
/**
 * Context keys that only file routes declare. Generated onto `Procedures` when one `HttpPlan` covers
 * both, so that `withContext` accepts every key of the deployment.
 */
export type RouteContext<C> = { readonly [routeContext]?: C };

// The union over a router. Its members are queried below, so the tree is walked only once.
type RouterContexts<P extends Procedures> =
  | {
      [K in keyof P]: P[K] extends Procedure
        ? inferProcedureContext<P[K]>
        : P[K] extends Procedures
          ? RouterContexts<P[K]>
          : never;
    }[keyof P & string]
  | (typeof routeContext extends keyof P ? Exclude<P[typeof routeContext], undefined> : never);
type KeysOf<C> = C extends unknown ? keyof C & string : never;
type SpecOf<C, K extends string> = C extends { readonly [Key in K]?: infer Spec }
  ? K extends keyof C
    ? Exclude<Spec, undefined>
    : never
  : never;
type RequiredKeys<T> = { [K in keyof T]-?: {} extends Pick<T, K> ? never : K }[keyof T];

/** Every context key some procedure of the router declares. */
export type RouterContextKeys<P extends Procedures> = KeysOf<RouterContexts<P>>;

type BindingsForContexts<C> = {
  readonly [K in KeysOf<C>]?:
    | ContextProvider
    | ("public" extends SpecOf<C, K> ? string : never)
    | null
    | undefined;
};
/**
 * Bindings `withContext` accepts for a router.
 * Any declared key accepts `null` (known absent) or `undefined` (not known yet) so one view
 * can represent loading, signed-out, and active states uniformly.
 */
export type RouterContextBindings<P extends Procedures> = BindingsForContexts<RouterContexts<P>>;

/**
 * Homomorphic constraint over the bindings argument of `withContext`, checking keys against
 * the router without an intersection so inline `value: ({ signal }) => ...` stays contextually typed.
 */
export type BindingsOf<P extends Procedures, N> = {
  readonly [K in keyof N]: K extends RouterContextKeys<P> ? N[K] : never;
};

// Erase concrete literal IDs and string values to `ContextProvider` so two views of different
// users or tenants share the same TypeScript type.
type SlotState<T> = T extends null | undefined ? T : ContextProvider;

type RebindOne<B, N> = {
  readonly [K in keyof B | RequiredKeys<N> | (keyof N & keyof B)]: K extends RequiredKeys<N>
    ? SlotState<N[K]>
    : K extends keyof B
      ? K extends keyof N
        ? SlotState<N[K]> | B[K]
        : B[K]
      : never;
};

/**
 * Resulting bindings after `withContext(view, bindings)`.
 * Distributes over unions so conditional bindings preserve `null` and `undefined` possibilities.
 */
export type Rebind<B, N> = N extends unknown
  ? B extends unknown
    ? RebindOne<B, N>
    : never
  : never;

/**
 * Keys a view with bindings `B` can never satisfy: never bound on this view, or strictly `null`
 * where required.
 */
export type UnboundContext<P extends { context?: unknown }, B, C = inferProcedureContext<P>> = {
  [K in keyof C]-?: K extends keyof B
    ? {} extends Pick<C, K>
      ? never
      : [Exclude<B[K], null>] extends [never]
        ? K
        : never
    : K;
}[keyof C] &
  string;

/**
 * Keys for which a view with bindings `B` may be idle: bound to `undefined` (waiting/loading),
 * or possibly `null` where required.
 */
export type IdleContext<P extends { context?: unknown }, B, C = inferProcedureContext<P>> = {
  [K in keyof C & keyof B]: undefined extends B[K]
    ? K
    : null extends B[K]
      ? {} extends Pick<C, K>
        ? never
        : K
      : never;
}[keyof C & keyof B] &
  string;

declare const missingContext: unique symbol;

/**
 * Takes the place of a method whose context is missing. Calling it is an error that states the fix.
 * The compiler prints the type of `this` in full, whatever the arguments, where it would print only
 * the name of an alias or interface. Returning a branded object rather than `never` also rejects
 * assigning an unbound method to an ordinary callback type.
 */
export type ContextRequired<K extends string> = (
  this: `Bind this first: withContext(view, { ${K}: ... })`,
  ...args: any[]
) => { readonly [missingContext]: K };

/** Standalone HTTP route. The generated marker carries only type information. */
export type FileRoute<P extends { kind: "upload" | "download" }> = {
  readonly kind: P["kind"];
  readonly path: string;
  readonly maxBytes: number;
  /** Context of this operation by key. */
  readonly context?: Readonly<
    Record<
      string,
      {
        readonly header: string;
        readonly bearer?: boolean | undefined;
        readonly required: boolean;
        readonly secret: boolean;
      }
    >
  >;
  readonly $types?: P;
};
