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
	| "idle"
	| "connecting"
	| "active"
	| "complete"
	| "error";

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
	state: SubscriptionState<unknown, unknown>;
}

const CONNECTING_STATE: SubscriptionState<never, never> = Object.freeze({
	status: "connecting",
	data: undefined,
	error: undefined,
});

/**
 * The state to render for `hash`. If `stored` came from another subscription
 * (the input changed or `skipToken` was passed and the effect hasn't run yet),
 * report a fresh state instead of the previous stream's data.
 */
export function stateForHash(
	stored: TaggedSubscriptionState,
	hash: string | null,
): SubscriptionState<unknown, unknown> {
	if (stored.hash === hash) return stored.state;
	return hash === null ? IDLE_STATE : CONNECTING_STATE;
}

type Callbacks = {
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

/** The parts of a subscription procedure's utils the hooks use. */
export interface SubscribableUtils {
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
 * Open a subscription and report each state change to `setState`.
 * `getOptions` is read on every event so callers can pass the latest callbacks
 * without resubscribing. Returns a function that closes the subscription.
 */
export function runSubscription(
	procedure: SubscribableUtils,
	getOptions: () => SubscribeOptions,
	setState: (state: SubscriptionState<unknown, unknown>) => void,
): () => void {
	let closed = false;
	let state: SubscriptionState<unknown, unknown> = {
		status: "connecting",
		data: undefined,
		error: undefined,
	};
	const update = (next: Partial<SubscriptionState<unknown, unknown>>) => {
		state = { ...state, ...next };
		setState(state);
	};
	update({});

	// The handlers below replace the caller's callbacks, which are read fresh per event.
	const sub = procedure.subscribe({
		...getOptions(),
		onStarted() {
			if (closed) return;
			update({ status: "active" });
			getOptions().onStarted?.();
		},
		onData(value) {
			if (closed) return;
			update({ status: "active", data: value });
			getOptions().onData?.(value);
		},
		onError(err) {
			if (closed) return;
			closed = true;
			update({ status: "error", error: err });
			getOptions().onError?.(err);
		},
		onComplete() {
			if (closed) return;
			closed = true;
			update({ status: "complete" });
			getOptions().onComplete?.();
		},
	});

	return () => {
		closed = true;
		sub.unsubscribe();
	};
}
