import type { ContextHeaderValue } from "./context";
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
  context?: Record<string, ContextHeaderValue | null>;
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
  /** Typed per-call context header values (PROTOCOL.md Section 8). */
  context?: Record<string, ContextHeaderValue | null> | undefined;
  /**
   * Mapping from context header key to HTTP header name, normally supplied once
   * to `createClient({ transport, contextHeaders })`.
   */
  contextHeaders?: Readonly<Record<string, string>> | undefined;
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

/** Change metadata emitted by a committed mutation (`change`) or the SSE `/_changes` feed. */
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

export type FeedTransportState =
  | { readonly type: "connecting"; readonly attempt: number }
  | { readonly type: "retrying"; readonly delayMs: number; readonly error?: unknown }
  | { readonly type: "closed"; readonly error?: unknown };

export interface ChangeFeedOptions {
  /** Base rspc endpoint URL (e.g. "/rspc" or "https://api.example.com/rspc"). */
  url: string;
  /**
   * Optional revision token (`<epoch>:<seq>`) or dynamic resolver called right before each
   * connect/reconnect attempt to replay missed changes after.
   */
  after?: string | (() => string | undefined) | undefined;
  /** Static or dynamic request headers. */
  headers?: HeadersInput | undefined;
  /** Bound context header providers (or dynamic getter) resolved on every connection attempt. */
  context?:
    | Record<string, ContextHeaderValue | null>
    | (() => Record<string, ContextHeaderValue | null> | undefined)
    | undefined;
  /** Mapping from context header key to HTTP header name. */
  contextHeaders?: Readonly<Record<string, string>> | undefined;
  /** Custom fetch implementation. Defaults to `globalThis.fetch`. */
  fetch?: FetchLike | undefined;
  /** Fetch credentials mode (`"include"`, `"same-origin"`, `"omit"`). */
  credentials?: RequestCredentialsMode | undefined;
  /** Abort signal to close the feed. */
  signal?: AbortSignal | undefined;
  /** Maximum buffered SSE frame size in characters (default 16 MiB). */
  maxSseBufferSize?: number | undefined;
  /**
   * Automatic reconnect policy (default `true` with jittered exponential backoff; retries once on
   * 401 when dynamic headers or context providers are configured before stopping on other 4xx
   * responses besides 408/429). Passing a custom function overrides the default retry rule.
   */
  reconnect?: boolean | ((attempt: number, error?: unknown) => number | false) | undefined;
  onEvent?: ((event: ChangeFeedEvent) => void) | undefined;
  onError?: ((error: RspcError<unknown, unknown>) => void) | undefined;
  onState?: ((state: FeedTransportState) => void) | undefined;
}

export interface HttpSubscriptionOptions {
  /** Default HTTP method for subscriptions. Defaults to `"GET"` (CLIENT-01). */
  method?: "GET" | "POST" | undefined;
  /** Maximum buffered SSE frame size in characters before aborting (default: 16 MiB). */
  maxSseBufferSize?: number | undefined;
}

export interface HttpChangeFeedOptions {
  /** Optional explicit feed base URL (defaults to the HTTP transport's `url`). */
  url?: string | undefined;
  /** Maximum buffered SSE frame size in characters (default 16 MiB). */
  maxSseBufferSize?: number | undefined;
  /** Automatic reconnect policy (see `ChangeFeedOptions["reconnect"]`). */
  reconnect?: ChangeFeedOptions["reconnect"];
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

export interface TransportSubscriptionOptions extends SubscriptionOptions<
  unknown,
  unknown,
  unknown
> {
  /** Pull transports await this after each item before parsing or reading more. */
  waitForDemand?(): Promise<void>;
}

export interface Transport {
  query(path: readonly string[], input: unknown, opts?: CallOptions): Promise<unknown>;
  /** Optional freshness-aware query returning `{ data, fresh }` or `{ unchanged: true, fresh }`. */
  queryFresh?(
    path: readonly string[],
    input: unknown,
    opts?: FreshQueryOptions,
  ): Promise<QueryResult>;
  mutation(
    path: readonly string[],
    input: unknown,
    opts?: MutationCallOptions,
  ): Promise<MutationResult>;
  /** Optional subscription capability (on HTTP, attach `subscriptions()` from `@rspc/client/sse`). */
  subscription?(
    path: readonly string[],
    input: unknown,
    opts?: TransportSubscriptionOptions,
  ): Unsubscribable;
  /** Optional live SSE `/_changes` feed (on HTTP, attach `changeFeed()` from `@rspc/client/sse`). */
  changeFeed?(opts?: Omit<ChangeFeedOptions, "url"> & { url?: string | undefined }): Unsubscribable;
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
        }[keyof P] extends never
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
  TFeed extends HttpCapability<NonNullable<Transport["changeFeed"]>> | undefined =
    | HttpCapability<NonNullable<Transport["changeFeed"]>>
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
  /** Opt into SSE subscriptions via `subscriptions()` from `@rspc/client/sse`. */
  subscriptions?: TSub;
  /** Opt into the live SSE freshness change feed via `changeFeed()` from `@rspc/client/sse`. */
  changeFeed?: TFeed;
}

export type inferProcedureInput<P extends Procedure> = P["input"];
export type inferProcedureOutput<P extends Procedure> = P["output"];
export type inferProcedureError<P extends Procedure> = P["error"];
export type inferProcedureMiddlewareError<P extends Procedure> = "middlewareError" extends keyof P
  ? Exclude<P["middlewareError"], undefined>
  : never;
export type inferProcedureContext<P extends Procedure> = "context" extends keyof P
  ? Exclude<P["context"], undefined>
  : never;

export type HasProcedureContext<P extends Procedure> = [inferProcedureContext<P>] extends [never]
  ? false
  : keyof inferProcedureContext<P> extends never
    ? false
    : true;

type NullableKeys<C> = {
  [K in keyof C]: null extends C[K] ? K : never;
}[keyof C];
export type RouterContextKeys<P extends Procedures, NullableOnly extends boolean = false> = {
  [K in keyof P]: P[K] extends Procedure
    ? [inferProcedureContext<P[K]>] extends [never]
      ? never
      : NullableOnly extends true
        ? NullableKeys<inferProcedureContext<P[K]>> & string
        : keyof inferProcedureContext<P[K]> & string
    : P[K] extends Procedures
      ? RouterContextKeys<P[K], NullableOnly>
      : never;
}[keyof P];

/** Generated context requirements keyed by path segments, including literal dots. */
export type ProcedureContext = readonly (readonly [
  path: readonly string[],
  headers: readonly (readonly [key: string, required: boolean])[],
])[];

export type ContextBindings<P extends Procedures> = {
  readonly [K in RouterContextKeys<P>]?:
    | ContextHeaderValue<K>
    | (K extends RouterContextKeys<P, true> ? null : never)
    | undefined;
};

type Satisfied<C, B> = {
  [K in keyof C]: [B] extends [Record<K, C[K]>] ? K : never;
}[keyof C];

type Overrides<C, B> = Omit<C, Satisfied<C, B>> & {
  [K in Satisfied<C, B>]?: C[K] | undefined;
};

/** Binding affects call arguments only. References keep the full procedure context. */
export type ContextField<P extends Procedure, B = unknown, C = inferProcedureContext<P>> =
  HasProcedureContext<P> extends false
    ? { context?: never }
    : [B] extends [C]
      ? { context?: Overrides<C, B> }
      : { context: Overrides<C, B> };

/** Standalone HTTP route. The generated marker carries only type information. */
export type FileRoute<P extends { kind: "upload" | "download" }> = {
  readonly kind: P["kind"];
  readonly path: string;
  readonly maxBytes: number;
  readonly $types?: P;
};
