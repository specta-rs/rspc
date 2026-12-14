import type { RspcError, Unsubscribable } from "@rspc/client";
import { hashKey, type SkipToken, skipToken } from "@tanstack/query-core";

/**
 * - `idle`: skipped with `skipToken`, nothing is connected.
 * - `connecting`: the request is open but the server has not started the stream.
 * - `active`: the stream started; `data` holds the latest value once one arrives.
 * - `complete`: the server ended the stream. `data` keeps the last value.
 * - `error`: the stream failed. `data` keeps the last value received before the error.
 */
export type SubscriptionStatus =
	"idle" | "connecting" | "active" | "complete" | "error";

export interface SubscriptionState<TData, TError> {
	status: SubscriptionStatus;
	/** The most recent value from the stream. */
	data: TData | undefined;
	error: TError | undefined;
}

export const IDLE_STATE: SubscriptionState<never, never> = Object.freeze({
	status: "idle",
	data: undefined,
	error: undefined,
});

/**
 * State tagged with the subscription it came from, so a hook can tell when the
 * stored state belongs to an earlier input.
 */
export interface TaggedSubscriptionState {
	hash: string | null;
	client: unknown;
	state: SubscriptionState<unknown, unknown>;
}

const CONNECTING_STATE: SubscriptionState<never, never> = Object.freeze({
	status: "connecting",
	data: undefined,
	error: undefined,
});

/**
 * The state to render for `hash` on `client`. If `stored` came from another
 * subscription (the input or client changed, or `skipToken` was passed, and the
 * effect hasn't run yet), report a fresh state instead of the previous stream's data.
 */
export function stateForHash(
	stored: TaggedSubscriptionState,
	hash: string | null,
	client: unknown,
): SubscriptionState<unknown, unknown> {
	if (stored.hash === hash && stored.client === client) return stored.state;
	return hash === null ? IDLE_STATE : CONNECTING_STATE;
}

type Callbacks = {
	reconnect?:
		| false
		| ((
				attempt: number,
				error: RspcError<unknown, unknown> | null,
		  ) => number | false);
	onStarted?: (() => void) | undefined;
	onData?: ((value: unknown) => void) | undefined;
	onError?: ((err: RspcError<unknown, unknown>) => void) | undefined;
	onComplete?: (() => void) | undefined;
};

export type SubscribeOptions = Callbacks & {
	input?: unknown;
	context?: unknown;
	[key: string]: unknown;
};

/**
 * Reads the `@rspc/client` instance behind a utils proxy. `Symbol.for` keeps it
 * the same symbol across the separately bundled entry points.
 */
export const UTILS_CLIENT: unique symbol = Symbol.for(
	"@rspc/tanstack-query/client",
);

/** The parts of a subscription procedure's utils the hooks use. */
export interface SubscribableUtils {
	readonly [UTILS_CLIENT]?: unknown;
	subscribe(opts: SubscribeOptions): Unsubscribable;
	subscriptionKey(opts: { input?: unknown; context?: unknown }): unknown;
}

export function isSkipToken(value: unknown): value is SkipToken {
	// Recognise both the local `skipToken` and a `skipToken` symbol imported from
	// another ESM/CJS copy of `@tanstack/query-core`.
	return value === skipToken || typeof value === "symbol";
}

/** Stable identity for the subscription, or `null` when skipped. Changes resubscribe. */
export function subscriptionHash(
	procedure: SubscribableUtils,
	opts: SubscribeOptions | SkipToken | undefined,
): string | null {
	if (isSkipToken(opts)) return null;
	return hashKey(
		procedure.subscriptionKey({
			input: opts?.input,
			context: opts?.context,
		}) as readonly unknown[],
	);
}

/**
 * Report an error thrown by a caller's callback without letting it reach the
 * transport. The transport closes the stream when a callback throws, but the
 * state would still say `active`.
 */
function reportCallbackError(err: unknown): void {
	const reporter = (globalThis as { reportError?: (error: unknown) => void })
		.reportError;
	if (typeof reporter === "function") reporter(err);
	else console.error("rspc: subscription callback threw an error", err);
}

function call(fn: (() => void) | undefined): void {
	if (!fn) return;
	try {
		fn();
	} catch (err) {
		reportCallbackError(err);
	}
}

function defaultReconnect(
	attempt: number,
	error: RspcError<unknown, unknown> | null,
) {
	if (
		!(error?.kind === "transport" && error.reconnectable) &&
		!(error?.kind === "framework" && error.code === "Unavailable")
	)
		return false;

	// Leave room for jitter even at the 30-second ceiling.
	const delay = Math.min(1_000 * 2 ** attempt, 25_000);
	return Math.round(delay * (1 + Math.random() * 0.2));
}

/**
 * Open a subscription and report each state change to `setState`.
 * `getOptions` is read on every event so callers can pass the latest callbacks
 * without resubscribing. A callback that throws is reported and the stream
 * keeps running. Returns a function that closes the subscription.
 */
export function runSubscription(
	procedure: SubscribableUtils,
	getOptions: () => SubscribeOptions,
	setState: (state: SubscriptionState<unknown, unknown>) => void,
): () => void {
	let disposed = false;
	let attempt = 0;
	let timer: ReturnType<typeof setTimeout> | undefined;
	let sub: Unsubscribable | undefined;
	let state: SubscriptionState<unknown, unknown> = CONNECTING_STATE;
	const update = (next: Partial<SubscriptionState<unknown, unknown>>) => {
		state = { ...state, ...next };
		setState(state);
	};

	function connect(customRetry = false) {
		if (disposed) return;
		timer = undefined;
		// A hook owns cancellation. Keep its reconnect policy out of the transport.
		const { signal: _signal, reconnect, ...options } = getOptions();
		// A new render may have disabled reconnects or switched keys before cleanup.
		if (attempt > 0 && (reconnect === false || (customRetry && !reconnect)))
			return;
		update({ status: "connecting", error: undefined });
		let ended = false;
		function finish(error: RspcError<unknown, unknown> | null) {
			if (disposed || ended) return;
			ended = true;
			if (error === null) {
				update({ status: "complete" });
				call(getOptions().onComplete);
			} else {
				update({ status: "error", error });
				const { onError } = getOptions();
				call(onError && (() => onError(error)));
			}
			const { reconnect } = getOptions();
			if (reconnect === false || disposed) return;
			call(() => {
				const delay = (reconnect ?? defaultReconnect)(attempt++, error);
				if (
					!disposed &&
					delay !== false &&
					Number.isFinite(delay) &&
					delay >= 0
				) {
					timer = setTimeout(
						() => connect(reconnect !== undefined),
						Math.min(delay, 2_147_483_647),
					);
				}
			});
		}
		const current = procedure.subscribe({
			...options,
			onStarted() {
				if (disposed || ended) return;
				update({ status: "active" });
				call(getOptions().onStarted);
			},
			onData(value) {
				if (disposed || ended) return;
				attempt = 0;
				update({ status: "active", data: value });
				const { onData } = getOptions();
				call(onData && (() => onData(value)));
			},
			onError: finish,
			onComplete: () => finish(null),
		});
		// A synchronous callback during a retry can dispose the owner before
		// subscribe returns its handle.
		if (disposed) current.unsubscribe();
		else sub = current;
	}

	connect();
	return () => {
		disposed = true;
		clearTimeout(timer);
		sub?.unsubscribe();
	};
}
