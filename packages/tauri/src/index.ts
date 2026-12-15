import {
	type CallOptions,
	decodeEnvelope,
	type MutationResult,
	mutationResult,
	type ProcedureKind,
	type RspcError,
	RspcFrameworkError,
	RspcTransportError,
	reportCallbackError,
	type SubscriptionOptions,
	type Transport,
	type Unsubscribable,
} from "@rspc/client";
import { Channel, invoke } from "@tauri-apps/api/core";

const COMMAND = "plugin:rspc|handle_rpc";
type WireRequest =
	| {
			method: "requestV3";
			params: { path: string; input: unknown; kind: ProcedureKind };
	  }
	| { method: "abort"; params: number };

type WireResponse = { status: number; envelope: unknown };

function request(
	path: string,
	input: unknown,
	kind: ProcedureKind,
): WireRequest {
	return { method: "requestV3", params: { path, input: input ?? null, kind } };
}

async function invokeCommand(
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

function unsupportedOptions(opts?: CallOptions) {
	if (
		opts?.headers !== undefined ||
		(opts?.context && Object.keys(opts.context).length)
	) {
		return new RspcFrameworkError(
			"ContextHeader",
			"Tauri IPC cannot send HTTP headers",
			0,
		);
	}
}

function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseResponse(raw: unknown, stream: boolean) {
	if (
		!isRecord(raw) ||
		typeof raw.status !== "number" ||
		!Number.isInteger(raw.status) ||
		raw.status < 100 ||
		raw.status > 599
	)
		return new RspcTransportError("invalid rspc IPC frame");
	return decodeEnvelope(raw.envelope, raw.status, stream);
}

function startError(raw: unknown): RspcError<unknown, unknown> | undefined {
	if (isRecord(raw)) {
		if (raw.type === "started") return;
		if (raw.type === "failed") {
			const error = parseResponse(raw.frame, false);
			if (error instanceof Error) return error;
		}
	}
	return new RspcTransportError("invalid rspc IPC command result");
}

function executeUnary(
	path: string,
	input: unknown,
	kind: "query" | "mutation",
	opts?: CallOptions,
): Promise<MutationResult> {
	const signal = opts?.signal;
	// CLIENT-07: reject with the caller's abort reason, never an RspcError.
	if (signal?.aborted) return Promise.reject(abortReason(signal));
	const unsupported = unsupportedOptions(opts);
	if (unsupported) return Promise.reject(unsupported);

	return new Promise<MutationResult>((resolve, reject) => {
		const channel = new Channel<WireResponse>();
		let settled = false;
		let invoked = false;
		let abortRequested = false;

		const cleanup = () => {
			signal?.removeEventListener("abort", onAbort);
			channel.onmessage = () => {};
		};

		const settle = <T>(fn: (value: T) => void, value: T) => {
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
			const response = parseResponse(raw, false);
			if (response instanceof Error) settle(reject, response);
			else if (response.type === "done")
				settle(reject, new RspcTransportError("unexpected done"));
			else settle(resolve, mutationResult(response));
		};

		signal?.addEventListener("abort", onAbort, { once: true });

		invokeCommand(request(path, input, kind), channel).then(
			(raw) => {
				invoked = true;
				if (!settled) {
					const error = startError(raw);
					if (error) settle(reject, error);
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
	opts?: SubscriptionOptions<unknown, unknown, unknown>,
): Unsubscribable {
	// CLIENT-07: an already-aborted signal receives no callbacks.
	if (opts?.signal?.aborted) return { unsubscribe() {} };
	const unsupported = unsupportedOptions(opts);
	if (unsupported) {
		let cancelled = false;
		queueMicrotask(() => {
			if (cancelled || opts?.signal?.aborted) return;
			try {
				opts?.onError?.(unsupported);
			} catch (err) {
				reportCallbackError(err);
			}
		});
		return {
			unsubscribe() {
				cancelled = true;
			},
		};
	}

	const channel = new Channel<WireResponse>();
	let stopped = false;
	let started = false;
	let invoked = false;
	let abortRequested = false;
	let queue: unknown[] = [];

	const stop = (cancel = true) => {
		if (stopped) return;
		stopped = true;
		opts?.signal?.removeEventListener("abort", onAbort);
		channel.onmessage = () => {};
		queue = [];
		if (!cancel) return;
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

	const fail = (err: RspcError<unknown, unknown>, cancel = false) => {
		if (stopped) return;
		stop(cancel);
		const onError = opts?.onError;
		if (onError) invokeCallback(() => onError(err), false);
	};

	const handle = (raw: unknown) => {
		if (stopped) return;
		const response = parseResponse(raw, true);
		if (response instanceof Error) {
			fail(response, response instanceof RspcTransportError);
			return;
		}
		if (response.type === "done") {
			stop(false);
			const onComplete = opts?.onComplete;
			if (onComplete) invokeCallback(onComplete, false);
			return;
		}
		const onData = opts?.onData;
		if (onData) invokeCallback(() => onData(response.data), true);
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

	invokeCommand(request(path, input, "subscription"), channel).then(
		(raw) => {
			invoked = true;
			if (abortRequested) {
				sendAbort(channel);
				return;
			}

			const error = startError(raw);
			if (error) {
				fail(error);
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

/** Protocol v3 over Tauri channels. Requires the matching Rust plugin.
 * HTTP headers and inline refreshes are unavailable. Mutation hints are preserved.
 */
export function tauriTransport(): Transport {
	return {
		async query(path, input, opts) {
			return (await executeUnary(path.join("."), input, "query", opts)).data;
		},
		mutation(path, input, opts) {
			return executeUnary(path.join("."), input, "mutation", opts);
		},
		subscription(path, input, opts) {
			return executeSubscription(path.join("."), input, opts);
		},
	};
}
