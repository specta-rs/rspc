import type { ContextHeaderValue } from "./context";
import type { RspcError } from "./error";

export type ProcedureKind = "query" | "mutation" | "subscription";

export type Procedure = {
	kind: ProcedureKind;
	input: unknown;
	output: unknown;
	error: unknown;
	context?: Record<string, ContextHeaderValue<string> | null>;
	middlewareError?: unknown;
};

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

export type FetchLike = (
	input: string,
	init?: FetchRequestInit,
) => Promise<Response>;

export type HeadersInput =
	HeadersRecord | (() => HeadersRecord | Promise<HeadersRecord>);

export interface CallOptions {
	signal?: AbortSignal | undefined;
	headers?: HeadersRecord | undefined;
	/** Override the HTTP method for queries or subscriptions (mutations always use POST). */
	method?: "GET" | "POST" | undefined;
	/** Typed per-call context header values (PROTOCOL.md Section 8). */
	context?: Record<string, ContextHeaderValue<string> | null> | undefined;
	/**
	 * Mapping from context header key to HTTP header name, normally supplied once
	 * to `createClient({ transport, contextHeaders })`.
	 */
	contextHeaders?: Readonly<Record<string, string>> | undefined;
}

/** Without either selector the whole query matches. An explicit null selects the unit input. */
export interface Invalidation {
	readonly path: readonly string[];
	readonly input?: unknown;
	readonly collectionV1?: Readonly<Record<string, string | boolean | number>>;
}

export interface RefreshRequest {
	readonly path: readonly string[];
	readonly input: unknown;
}

export interface CreatedDetailRequest {
	readonly path: readonly string[];
	readonly from: "createdDetail";
}

export interface SingleFlightOptions {
	/** Maximum distinct query inputs sent to the server (protocol ceiling 32). */
	maxCandidates?: number | undefined;
	/** Total optional read time after the write. Cannot extend the server deadline. */
	timeoutMs?: number | undefined;
	/** Request at most this many matching reads. Zero skips all offers. */
	maxReads?: number | undefined;
}

export interface MutationCallOptions extends CallOptions, SingleFlightOptions {
	refresh?: readonly (RefreshRequest | CreatedDetailRequest)[];
}

export interface MutationResult<T = unknown> {
	readonly data: T;
	readonly invalidations: readonly Invalidation[];
	readonly refreshed: readonly { index: number; data: unknown }[];
}

export interface SingleFlight {
	/** Generated pairs of mutation path and declared detail query path. */
	readonly createdDetails?: readonly (readonly [
		readonly string[],
		readonly string[],
	])[];
	readonly queries: readonly (readonly string[])[];
	readonly mutations: readonly (readonly string[])[];
	/** Only explicit entries may bypass overlap tracking. */
	readonly nonInvalidatingMutations?: readonly (readonly string[])[];
}

export interface SubscriptionObserver<
	TValue,
	TError,
	TMiddlewareError = never,
> {
	onStarted: () => void;
	onData: (value: TValue) => void;
	onError: (err: RspcError<TError, TMiddlewareError>) => void;
	onComplete: () => void;
}

export interface SubscriptionOptions<TValue, TError, TMiddlewareError = never>
	extends Partial<SubscriptionObserver<TValue, TError, TMiddlewareError>>,
		CallOptions {}

export interface IterateOptions extends CallOptions {
	/** Maximum undelivered items from a push transport (default 1024). */
	capacity?: number | undefined;
}

export interface SubscriptionIterator<T>
	extends AsyncIterableIterator<T, void> {
	return(): Promise<IteratorReturnResult<void>>;
}

export interface TransportSubscriptionOptions
	extends SubscriptionOptions<unknown, unknown, unknown> {
	/** Pull transports await this after each item before parsing or reading more. */
	waitForDemand?(): Promise<void>;
}

export interface Transport {
	query(
		path: readonly string[],
		input: unknown,
		opts?: CallOptions,
	): Promise<unknown>;
	mutation(
		path: readonly string[],
		input: unknown,
		opts?: MutationCallOptions,
	): Promise<MutationResult>;
	subscription(
		path: readonly string[],
		input: unknown,
		opts?: TransportSubscriptionOptions,
	): Unsubscribable;
}

export interface HttpTransportOptions {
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
	/** Default HTTP method for subscriptions. Defaults to `"GET"` (CLIENT-01). */
	subscriptionMethod?: "GET" | "POST" | undefined;
	/** Credentials mode forwarded to `fetch` (e.g. `"include"` or `"same-origin"`). */
	credentials?: RequestCredentialsMode | undefined;
	/** Maximum buffered SSE frame size in characters before aborting with a transport error (default: 16 MiB). */
	maxSseBufferSize?: number | undefined;
}

export type inferProcedureInput<P extends Procedure> = P["input"];
export type inferProcedureOutput<P extends Procedure> = P["output"];
export type inferProcedureError<P extends Procedure> = P["error"];
export type inferProcedureMiddlewareError<P extends Procedure> =
	"middlewareError" extends keyof P
		? Exclude<P["middlewareError"], undefined>
		: never;
export type inferProcedureContext<P extends Procedure> =
	"context" extends keyof P ? Exclude<P["context"], undefined> : never;

export type HasProcedureContext<P extends Procedure> = [
	inferProcedureContext<P>,
] extends [never]
	? false
	: keyof inferProcedureContext<P> extends never
		? false
		: true;

type NullableKeys<C> = {
	[K in keyof C]: null extends C[K] ? K : never;
}[keyof C];
export type RouterContextKeys<
	P extends Procedures,
	NullableOnly extends boolean = false,
> = {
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
export type ContextField<
	P extends Procedure,
	B = unknown,
	C = inferProcedureContext<P>,
> =
	HasProcedureContext<P> extends false
		? { context?: never }
		: [B] extends [C]
			? { context?: Overrides<C, B> }
			: { context: Overrides<C, B> };
