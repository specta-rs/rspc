import type { RspcError } from "./error";

export type ProcedureKind = "query" | "mutation" | "subscription";

export type Procedure = {
	kind: ProcedureKind;
	input: unknown;
	output: unknown;
	error: unknown;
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
	| HeadersRecord
	| (() => HeadersRecord | Promise<HeadersRecord>);

export interface CallOptions {
	signal?: AbortSignal | undefined;
	headers?: HeadersRecord | undefined;
	/** Override the HTTP method for queries or subscriptions (mutations always use POST). */
	method?: "GET" | "POST" | undefined;
}

export interface SubscriptionObserver<TValue, TError> {
	onStarted: () => void;
	onData: (value: TValue) => void;
	onError: (err: RspcError<TError>) => void;
	onComplete: () => void;
}

export interface SubscriptionOptions<TValue, TError>
	extends Partial<SubscriptionObserver<TValue, TError>>,
		CallOptions {}

export interface Transport {
	query(path: string, input: unknown, opts?: CallOptions): Promise<unknown>;
	mutation(path: string, input: unknown, opts?: CallOptions): Promise<unknown>;
	subscription(
		path: string,
		input: unknown,
		opts?: SubscriptionOptions<unknown, unknown>,
	): Unsubscribable;
}

export interface HttpTransportOptions {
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
