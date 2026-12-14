import {
	type CallOptions,
	RspcDomainError,
	type RspcError,
	RspcFrameworkError,
	RspcTransportError,
	type SubscriptionOptions,
	type Transport,
	type Unsubscribable,
} from "@rspc/client";
import { Channel, invoke } from "@tauri-apps/api/core";

const COMMAND = "plugin:rspc|handle_rpc";
const SUCCESS_CODE = 200;

/**
 * A request accepted by `tauri-plugin-rspc` (`integrations/tauri/src/lib.rs`).
 * `Abort` takes the id of the Tauri `Channel` that started the call.
 */
type WireRequest =
	| { method: "request"; params: { path: string; input: unknown } }
	| { method: "abort"; params: number };

/**
 * One frame of the plugin's `Channel`. `{ code, value }` is a result and
 * `null` terminates the call (`Response::Done`).
 */
type WireResponse = { code: number; value: unknown } | null;

/**
 * The value `invoke` resolves with. Pre-execution failures (unknown path,
 * bad input, a synchronous handler panic) are returned here instead of being
 * sent on the channel, so the client knows whether execution started.
 */
type WireCommandResult =
	| { type: "started" }
	| { type: "failed"; code: number; value: unknown }
	| { type: "aborted" };

/** Marker that `ProcedureError` uses to tag non-domain failures. */
const FRAMEWORK_MARKER = "~rspc";

/** Maps `ProcedureError::variant` onto the protocol's failure codes. */
const FAILURE_CODE_BY_VARIANT: Record<string, string> = {
	NotFound: "NotFound",
	Deserialize: "BadInput",
	Downcast: "BadInput",
	ResolverPanic: "Internal",
};

function request(path: string, input: unknown): WireRequest {
	return {
		method: "request",
		params: { path, input: input ?? null },
	};
}

function invokeCommand(
	req: WireRequest,
	channel: Channel<WireResponse>,
): Promise<unknown> {
	return invoke(COMMAND, { req, channel });
}

function sendAbort(channel: Channel<WireResponse>): void {
	// The request is no longer interesting, so a failing abort is ignored.
	void invoke(COMMAND, {
		req: { method: "abort", params: channel.id },
		channel,
	}).catch(() => {});
}

function abortReason(signal: AbortSignal): unknown {
	return (
		signal.reason ??
		new DOMException("The operation was aborted.", "AbortError")
	);
}

function reportCallbackError(err: unknown): void {
	const reporter = (globalThis as { reportError?: (error: unknown) => void })
		.reportError;
	if (typeof reporter === "function") {
		reporter(err);
	} else {
		queueMicrotask(() => {
			throw err;
		});
	}
}

function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseResponse(raw: unknown): WireResponse | RspcTransportError {
	if (raw === null) return null;
	if (!isRecord(raw)) {
		return new RspcTransportError("rspc tauri response is not an object");
	}
	if (typeof raw.code !== "number" || !("value" in raw)) {
		return new RspcTransportError(
			"rspc tauri response is missing its code or value",
		);
	}
	return { code: raw.code, value: raw.value };
}

function parseCommandResult(
	raw: unknown,
): WireCommandResult | RspcTransportError {
	if (!isRecord(raw) || typeof raw.type !== "string") {
		return new RspcTransportError(
			"rspc tauri command returned an invalid result",
		);
	}
	switch (raw.type) {
		case "started":
			return { type: "started" };
		case "aborted":
			return { type: "aborted" };
		case "failed":
			if (typeof raw.code !== "number" || !("value" in raw)) {
				return new RspcTransportError(
					"rspc tauri command returned an invalid failure",
				);
			}
			return { type: "failed", code: raw.code, value: raw.value };
		default:
			return new RspcTransportError(
				`rspc tauri command returned an unknown result type "${raw.type}"`,
			);
	}
}

function toRspcError(response: { code: number; value: unknown }): RspcError {
	const { code, value } = response;

	// The plugin serializes `ProcedureError` as
	// `{ "~rspc": true, variant, message }` for everything except resolver
	// errors, which are sent as the resolver's own (domain) value.
	if (isRecord(value) && value[FRAMEWORK_MARKER] === true) {
		const variant =
			typeof value.variant === "string" ? value.variant : "Internal";
		const message =
			typeof value.message === "string"
				? value.message
				: "rspc procedure failed";
		return new RspcFrameworkError(
			FAILURE_CODE_BY_VARIANT[variant] ?? variant,
			message,
			code,
		);
	}

	return new RspcDomainError(value, code);
}

function executeUnary(
	path: string,
	input: unknown,
	opts?: CallOptions,
): Promise<unknown> {
	const signal = opts?.signal;
	// CLIENT-07: reject with the caller's abort reason, never an RspcError.
	if (signal?.aborted) return Promise.reject(abortReason(signal));

	return new Promise<unknown>((resolve, reject) => {
		const channel = new Channel<WireResponse>();
		let settled = false;
		let invoked = false;
		let abortRequested = false;

		const cleanup = () => {
			signal?.removeEventListener("abort", onAbort);
			channel.onmessage = () => {};
		};

		const settle = (fn: (value: unknown) => void, value: unknown) => {
			if (settled) return;
			settled = true;
			cleanup();
			fn(value);
		};

		const onAbort = () => {
			if (settled) return;
			abortRequested = true;
			settle(reject, abortReason(signal!));
			if (invoked) sendAbort(channel);
		};

		channel.onmessage = (raw) => {
			if (settled) return;
			const response = parseResponse(raw);
			if (response instanceof RspcTransportError) {
				settle(reject, response);
				return;
			}
			if (response === null) {
				settle(
					reject,
					new RspcTransportError(
						"rspc tauri request completed without a response",
					),
				);
				return;
			}
			if (response.code === SUCCESS_CODE) {
				settle(resolve, response.value);
			} else {
				settle(reject, toRspcError(response));
			}
		};

		signal?.addEventListener("abort", onAbort, { once: true });

		invokeCommand(request(path, input), channel).then(
			(raw) => {
				invoked = true;
				if (!settled) {
					const result = parseCommandResult(raw);
					if (result instanceof RspcTransportError) {
						settle(reject, result);
					} else if (result.type === "failed") {
						settle(
							reject,
							toRspcError({ code: result.code, value: result.value }),
						);
					}
				}
				// The plugin registers the call before `invoke` resolves, so the
				// abort is guaranteed to find it now.
				if (abortRequested) sendAbort(channel);
			},
			(cause) => {
				invoked = true;
				if (settled) return;
				settle(
					reject,
					new RspcTransportError("rspc tauri invoke failed", { cause }),
				);
			},
		);
	});
}

function executeSubscription(
	path: string,
	input: unknown,
	opts?: SubscriptionOptions<unknown, unknown>,
): Unsubscribable {
	// CLIENT-07: an already-aborted signal receives no callbacks.
	if (opts?.signal?.aborted) return { unsubscribe() {} };

	const channel = new Channel<WireResponse>();
	let stopped = false;
	let started = false;
	let invoked = false;
	let abortRequested = false;
	let queue: unknown[] = [];

	const stop = () => {
		if (stopped) return;
		stopped = true;
		opts?.signal?.removeEventListener("abort", onAbort);
		channel.onmessage = () => {};
		queue = [];
		// Cancelling the call drops the Rust-side task and its stream.
		abortRequested = true;
		if (invoked) sendAbort(channel);
	};

	const invokeCallback = (
		fn: (() => void) | undefined,
		stopOnThrow: boolean,
	): boolean => {
		if (!fn) return true;
		try {
			fn();
			return true;
		} catch (err) {
			if (stopOnThrow) stop();
			reportCallbackError(err);
			return false;
		}
	};

	const fail = (err: RspcError) => {
		if (stopped) return;
		stop();
		const onError = opts?.onError;
		if (onError) invokeCallback(() => onError(err), false);
	};

	const handle = (raw: unknown) => {
		if (stopped) return;
		const response = parseResponse(raw);
		if (response instanceof RspcTransportError) {
			fail(response);
			return;
		}
		if (response === null) {
			stop();
			const onComplete = opts?.onComplete;
			if (onComplete) invokeCallback(onComplete, false);
			return;
		}
		if (response.code === SUCCESS_CODE) {
			const onData = opts?.onData;
			if (onData) invokeCallback(() => onData(response.value), true);
			return;
		}
		fail(toRspcError(response));
	};

	// Frames can arrive before `invoke` resolves; hold them so `onStarted`
	// always runs first. Pre-execution failures arrive through the command
	// result instead, so they never queue a frame.
	const flush = () => {
		const pending = queue;
		queue = [];
		for (const raw of pending) {
			handle(raw);
			if (stopped) return;
		}
	};

	const markStarted = () => {
		if (started || stopped) return;
		started = true;
		if (!invokeCallback(opts?.onStarted, true)) return;
		flush();
	};

	const onAbort = () => {
		stop();
	};

	channel.onmessage = (raw) => {
		if (stopped) return;
		if (!started) {
			queue.push(raw);
			return;
		}
		handle(raw);
	};

	opts?.signal?.addEventListener("abort", onAbort, { once: true });

	invokeCommand(request(path, input), channel).then(
		(raw) => {
			invoked = true;
			if (abortRequested) {
				sendAbort(channel);
				return;
			}

			const result = parseCommandResult(raw);
			if (result instanceof RspcTransportError) {
				fail(result);
				return;
			}
			if (result.type === "failed") {
				// Execution never started, so unlike the HTTP transport there is
				// no stream to establish and no `onStarted`.
				queue = [];
				fail(toRspcError({ code: result.code, value: result.value }));
				return;
			}
			if (result.type === "aborted") {
				stop();
				return;
			}
			markStarted();
		},
		(cause) => {
			invoked = true;
			if (abortRequested) return;
			fail(new RspcTransportError("rspc tauri invoke failed", { cause }));
		},
	);

	return {
		unsubscribe() {
			stop();
		},
	};
}

/**
 * Transport for the `tauri-plugin-rspc` plugin
 * (`integrations/tauri/src/lib.rs`).
 *
 * Wire format:
 * - Calls go through `invoke("plugin:rspc|handle_rpc", { req, channel })`.
 *   `req` is `{ method: "request", params: { path, input } }` or
 *   `{ method: "abort", params: channelId }`.
 * - `invoke` resolves with `{ type: "started" }` when execution started,
 *   `{ type: "failed", code, value }` when it failed before execution (unknown
 *   path, bad input, a synchronous handler panic), or `{ type: "aborted" }`
 *   for an abort request. `onStarted` only runs for `"started"`; a
 *   `"failed"` result goes to `onError` (or rejects a unary call) without
 *   `onStarted`.
 * - The plugin answers on the `Channel` with `{ code, value }` frames and
 *   sends `null` (`Response::Done`) to finish. The channel id is the
 *   request/subscription id, so `unsubscribe()` and an aborted signal send an
 *   abort for it. Frames can arrive before `invoke` resolves, so they are
 *   buffered until `onStarted` has run.
 *
 * Response mapping:
 * - `200`: `value` is the procedure output.
 * - Any other code whose value carries the plugin's
 *   `{ "~rspc": true, variant, message }` marker is a framework failure ->
 *   `RspcFrameworkError` (`NotFound` -> `NotFound`,
 *   `Deserialize`/`Downcast` -> `BadInput`, `ResolverPanic` -> `Internal`)
 *   with the reported code as `status`.
 * - Any other code carries the procedure's serialized domain error ->
 *   `RspcDomainError` with the reported code as `status`. The Rust plugin
 *   reports resolver errors with code `500`, so that is the status a domain
 *   error gets over Tauri.
 * - `invoke` rejection, malformed frames, and a unary call that ends before
 *   producing a value are `RspcTransportError`.
 *
 * `CallOptions.headers` and `CallOptions.method` do not apply to IPC.
 */
export function tauriTransport(): Transport {
	return {
		query(path, input, opts) {
			return executeUnary(path.join("."), input, opts);
		},
		async mutation(path, input, opts) {
			return {
				data: await executeUnary(path.join("."), input, opts),
				invalidations: [],
				refreshed: [],
			};
		},
		subscription(path, input, opts) {
			return executeSubscription(path.join("."), input, opts);
		},
	};
}
