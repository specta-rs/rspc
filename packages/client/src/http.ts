import { createParser } from "eventsource-parser";
import { type ContextHeaderValue, isContextHeaderValue } from "./context";
import {
	RspcDomainError,
	type RspcError,
	RspcFrameworkError,
	RspcMiddlewareError,
	RspcTransportError,
} from "./error";
import type {
	CallOptions,
	FetchLike,
	FetchRequestInit,
	HeadersInput,
	HeadersRecord,
	HttpTransportOptions,
	Invalidation,
	MutationResult,
	RefreshRequest,
	SingleFlightOptions,
	SubscriptionOptions,
	Transport,
	Unsubscribable,
} from "./types";

const DEFAULT_MAX_SSE_BUFFER_SIZE = 16 * 1024 * 1024;

type Success = {
	type: "ok";
	data: unknown;
	invalidations?: unknown;
	refreshed?: unknown;
};
type UnaryEnvelope = Success | RspcError<unknown, unknown>;
type ParsedEnvelope = UnaryEnvelope | { type: "done" };

function parseEnvelope(
	rawText: string,
	status: number,
	inStream: false,
): UnaryEnvelope;
function parseEnvelope(
	rawText: string,
	status: number,
	inStream: true,
): ParsedEnvelope;
function parseEnvelope(
	rawText: string,
	status: number,
	inStream: boolean,
): ParsedEnvelope {
	let parsed: unknown;
	try {
		parsed = JSON.parse(rawText);
	} catch (cause) {
		return new RspcTransportError("rspc response is not valid JSON", {
			cause,
			status,
		});
	}

	if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
		return new RspcTransportError("rspc response is not an envelope object", {
			status,
		});
	}

	const record = parsed as Record<string, unknown>;
	switch (record.type) {
		case "ok":
			if (!Object.hasOwn(record, "data")) {
				return new RspcTransportError(
					'rspc "ok" envelope is missing "data" field',
					{ status },
				);
			}
			return {
				type: "ok",
				data: record.data,
				invalidations: record.invalidations,
				refreshed: record.refreshed,
			};

		case "error":
		case "middleware_error":
			if (!Object.hasOwn(record, "error")) {
				return new RspcTransportError(
					`rspc "${record.type}" envelope is missing "error" field`,
					{ status },
				);
			}
			return record.type === "error"
				? new RspcDomainError(record.error, status)
				: new RspcMiddlewareError(record.error, status);

		case "failure":
			if (
				typeof record.code !== "string" ||
				typeof record.message !== "string"
			) {
				return new RspcTransportError(
					'rspc "failure" envelope requires string "code" and "message"',
					{ status },
				);
			}
			return new RspcFrameworkError(record.code, record.message, status);

		case "done":
			if (!inStream) {
				return new RspcTransportError(
					'rspc "done" envelope is only valid inside an SSE stream',
					{ status },
				);
			}
			return { type: "done" };

		default:
			return new RspcTransportError("rspc envelope has unknown type", {
				status,
			});
	}
}

function isInvalidation(hint: unknown): hint is Invalidation {
	if (!hint || typeof hint !== "object" || !("path" in hint)) return false;
	const { path } = hint;
	return (
		Array.isArray(path) &&
		path.length > 0 &&
		path.every((segment) => typeof segment === "string" && segment.length > 0)
	);
}

function isEventStream(headers: Headers): boolean {
	const ct = headers.get("content-type");
	if (!ct) return false;
	const essence = ct.split(";", 1)[0]?.trim().toLowerCase();
	return essence === "text/event-stream";
}

function splitBaseUrl(url: string): { path: string; query: string } {
	// Strip the fragment first: a "#" may contain "?" but never belongs on the wire.
	const hashIndex = url.indexOf("#");
	const withoutFragment = hashIndex === -1 ? url : url.slice(0, hashIndex);
	const queryIndex = withoutFragment.indexOf("?");
	const path =
		queryIndex === -1 ? withoutFragment : withoutFragment.slice(0, queryIndex);
	const query = queryIndex === -1 ? "" : withoutFragment.slice(queryIndex + 1);
	return { path: path.replace(/\/+$/, ""), query };
}

function serializeInput(input: unknown): string {
	try {
		const serialized = JSON.stringify(input ?? null);
		return serialized === undefined ? "null" : serialized;
	} catch (cause) {
		throw new RspcTransportError("failed to serialize rspc input to JSON", {
			cause,
		});
	}
}

// Compare parsed JSON without depending on object member order.
function equalJson(a: unknown, b: unknown): boolean {
	if (a === b) return true;
	if (
		!a ||
		!b ||
		typeof a !== "object" ||
		typeof b !== "object" ||
		Array.isArray(a) !== Array.isArray(b)
	)
		return false;
	const keys = Object.keys(a);
	return (
		keys.length === Object.keys(b).length &&
		keys.every(
			(k) =>
				Object.hasOwn(b, k) && equalJson(Reflect.get(a, k), Reflect.get(b, k)),
		)
	);
}

type Offer = RefreshRequest & { slots: number[] };

/** Validate read budgets before dispatch. A zero budget turns off all offers. */
export function singleFlightEnabled(options: SingleFlightOptions): boolean {
	for (const key of ["maxCandidates", "maxReads", "timeoutMs"] as const) {
		const value = options[key];
		if (value !== undefined && (!Number.isSafeInteger(value) || value < 0))
			throw new RangeError(`${key} must be a non-negative safe integer`);
	}
	return (
		options.maxCandidates !== 0 &&
		options.maxReads !== 0 &&
		options.timeoutMs !== 0
	);
}

function prepareOffers(
	requests: readonly RefreshRequest[],
	available: number,
	options: SingleFlightOptions,
) {
	if (!singleFlightEnabled(options)) return undefined;
	const { maxReads, maxCandidates = 32, timeoutMs } = options;
	const limit =
		(maxReads === undefined ? "" : `,"maxReads":${maxReads}`) +
		(timeoutMs === undefined ? "" : `,"timeoutMs":${timeoutMs}`);
	const count = Math.min(32, maxCandidates);
	const offers: Offer[] = [];
	const items: string[] = [];
	let remaining =
		Math.min(8192, available) - ',"refresh":[]'.length - limit.length;
	if (remaining > 0) {
		const encoder = new TextEncoder();
		requests.forEach(({ path, input }, slot) => {
			try {
				const raw = JSON.stringify(input ?? null);
				if (raw === undefined || raw.length > 8192) return;
				const value: unknown = JSON.parse(raw);
				const same = offers.find(
					(o) => equalJson(o.path, path) && equalJson(o.input, value),
				);
				if (same) {
					same.slots.push(slot);
					return;
				}
				if (offers.length >= count) return;
				const item = `{"path":${JSON.stringify(path)},"input":${raw}}`;
				const bytes = encoder.encode(item).length + (items.length ? 1 : 0);
				if (bytes > remaining) return;
				remaining -= bytes;
				items.push(item);
				offers.push({ path, input: value, slots: [slot] });
			} catch {
				// Optional, unserializable inputs cannot fail the write.
			}
		});
	}
	return {
		offers,
		field: items.length ? `,"refresh":[${items.join(",")}]${limit}` : "",
	};
}

function mutationResult(envelope: Success, offers?: Offer[]): MutationResult {
	const hints = envelope.invalidations;
	const invalidations = Array.isArray(hints)
		? hints.filter(isInvalidation)
		: [];
	if (
		hints !== undefined &&
		(!Array.isArray(hints) || invalidations.length !== hints.length)
	) {
		reportCallbackError(
			new RspcTransportError("invalid rspc invalidation hints"),
		);
	}
	const refreshed: { index: number; data: unknown }[] = [];
	if (offers?.length && Array.isArray(envelope.refreshed)) {
		const results = new Map<number, unknown>();
		for (const entry of envelope.refreshed) {
			const index = entry?.index;
			if (!Number.isInteger(index) || index < 0 || index >= offers.length)
				continue;
			// A repeated index invalidates every copy, even if one lacked data.
			results.set(index, results.has(index) ? undefined : entry.data);
		}
		for (const [index, data] of results) {
			const offer = offers[index];
			if (
				!offer ||
				data === undefined ||
				!invalidations.some(
					(h) =>
						equalJson(h.path, offer.path) &&
						(!Object.hasOwn(h, "input") || equalJson(h.input, offer.input)),
				)
			)
				continue;
			for (const slot of offer.slots) refreshed.push({ index: slot, data });
		}
	}
	return { data: envelope.data, invalidations, refreshed };
}

function buildRequestUrl(
	base: { path: string; query: string },
	path: string,
	method: "GET" | "POST",
	input: unknown,
): string {
	let encodedPath: string;
	try {
		encodedPath = encodeURIComponent(path);
	} catch (cause) {
		throw new RspcTransportError("failed to encode rspc procedure path", {
			cause,
		});
	}
	const endpoint = `${base.path}/${encodedPath}`;
	if (method === "POST" || input === null || input === undefined) {
		return base.query.length > 0 ? `${endpoint}?${base.query}` : endpoint;
	}
	let serialized: string | undefined;
	try {
		serialized = JSON.stringify(input);
	} catch (cause) {
		throw new RspcTransportError("failed to serialize rspc input to JSON", {
			cause,
		});
	}
	if (serialized === undefined) {
		return base.query.length > 0 ? `${endpoint}?${base.query}` : endpoint;
	}
	const inputParam = `input=${encodeURIComponent(serialized)}`;
	// Keep any query string from the configured base URL; input goes last.
	return base.query.length > 0
		? `${endpoint}?${base.query}&${inputParam}`
		: `${endpoint}?${inputParam}`;
}

function applyHeadersRecord(
	target: Headers,
	source: HeadersRecord,
	overrideExisting: boolean,
): void {
	if (Array.isArray(source)) {
		if (overrideExisting) {
			for (const [key] of source) {
				target.delete(key);
			}
		}
		for (const [key, value] of source) {
			target.append(key, value);
		}
	} else if ("forEach" in source && typeof source.forEach === "function") {
		(
			source as {
				forEach(callbackfn: (value: string, key: string) => void): void;
			}
		).forEach((value, key) => {
			target.set(key, value);
		});
	} else {
		for (const [key, value] of Object.entries(source)) {
			target.set(key, value);
		}
	}
}

class HeaderResolutionError {
	constructor(readonly cause: unknown) {}
}

async function resolveHeadersAndContext(
	transportHeaders: HeadersInput | undefined,
	callHeaders: HeadersRecord | undefined,
	context: Record<string, ContextHeaderValue<string> | null> | undefined,
	contextHeaders: Readonly<Record<string, string>> | undefined,
	method: "GET" | "POST",
	signal: AbortSignal | undefined,
): Promise<Headers> {
	const contextEntries: {
		key: string;
		headerName: string;
		entry: ContextHeaderValue<string>;
	}[] = [];

	if (context !== undefined) {
		for (const [key, entry] of Object.entries(context)) {
			const headerName = contextHeaders?.[key];
			if (!headerName) {
				throw new RspcFrameworkError(
					"ContextHeader",
					`missing contextHeaders mapping for context header "${key}"`,
					0,
				);
			}
			if (entry === null || entry === undefined) {
				continue;
			}
			if (!isContextHeaderValue(entry) || entry.key !== key) {
				throw new RspcFrameworkError(
					"ContextHeader",
					`invalid context header value for key "${key}"`,
					0,
				);
			}
			contextEntries.push({ key, headerName, entry });
		}
	}

	// PROTOCOL.md CTX-06: resolve transport headers and all non-null context header
	// values concurrently, passing `{ signal }` to every context value callback.
	const transportHeadersPromise: Promise<HeadersRecord | undefined> =
		typeof transportHeaders === "function"
			? Promise.resolve()
					.then(() => transportHeaders())
					.catch((cause) => {
						throw new HeaderResolutionError(cause);
					})
			: Promise.resolve(transportHeaders);

	const contextValuePromises = contextEntries.map(
		async ({ key, headerName, entry }) => {
			const raw = await entry.value({ signal });
			// PROTOCOL.md CTX-07: reject non-string or empty values locally without sending HTTP
			// and without echoing the value in the error message.
			if (typeof raw !== "string" || raw.length === 0) {
				throw new RspcFrameworkError(
					"ContextHeader",
					`context header "${key}" resolved to an empty value`,
					0,
				);
			}
			return { key, headerName, value: raw };
		},
	);

	const [resolvedTransportHeaders, ...resolvedContextValues] =
		await Promise.all([transportHeadersPromise, ...contextValuePromises]);

	const headers = new Headers();

	if (resolvedTransportHeaders !== undefined) {
		applyHeadersRecord(headers, resolvedTransportHeaders, false);
	}

	if (callHeaders !== undefined) {
		applyHeadersRecord(headers, callHeaders, true);
	}

	// PROTOCOL.md CTX-06: strip all declared context headers from static and
	// per-call `headers` before applying per-call context values.
	if (contextHeaders !== undefined) {
		for (const headerName of Object.values(contextHeaders)) {
			headers.delete(headerName);
		}
	}

	for (const { key, headerName, value } of resolvedContextValues) {
		try {
			headers.set(headerName, value);
		} catch {
			throw new RspcFrameworkError(
				"ContextHeader",
				`context header "${key}" resolved to an invalid HTTP header value`,
				0,
			);
		}
	}

	if (method === "POST") {
		// PROTOCOL.md CLIENT-01 / IN-03: POST must carry application/json.
		headers.set("Content-Type", "application/json");
	} else {
		// Avoid unnecessary cross-origin CORS preflights on GET.
		headers.delete("content-type");
	}

	return headers;
}

function abortReason(signal: AbortSignal): unknown {
	return (
		signal.reason ??
		new DOMException("The operation was aborted.", "AbortError")
	);
}

function throwIfAborted(signal: AbortSignal | undefined): void {
	if (!signal?.aborted) return;
	if (typeof signal.throwIfAborted === "function") {
		signal.throwIfAborted();
	}
	throw abortReason(signal);
}

/**
 * Resolves headers and context headers concurrently, rejecting with the exact abort
 * reason as soon as the signal aborts instead of waiting for slow promises to settle.
 */
async function resolveHeadersAndContextOrAbort(
	transportHeaders: HeadersInput | undefined,
	opts: CallOptions | undefined,
	method: "GET" | "POST",
	signal: AbortSignal | undefined,
): Promise<Headers> {
	const resolving = resolveHeadersAndContext(
		transportHeaders,
		opts?.headers,
		opts?.context,
		opts?.contextHeaders,
		method,
		signal,
	);
	if (!signal) return resolving;

	return new Promise<Headers>((resolve, reject) => {
		const onAbort = () => {
			reject(abortReason(signal));
		};
		signal.addEventListener("abort", onAbort, { once: true });
		resolving.then(
			(value) => {
				signal.removeEventListener("abort", onAbort);
				resolve(value);
			},
			(err) => {
				signal.removeEventListener("abort", onAbort);
				reject(err);
			},
		);
		// Attach the rejection handler above before rejecting a pre-aborted signal,
		// so abandoned promises never become unhandled rejections.
		if (signal.aborted) onAbort();
	});
}

/**
 * Reports an error thrown by a user callback. Prefers `globalThis.reportError`;
 * when it is missing (for example in Node SSR) it logs with `console.error`
 * instead of rethrowing, which would crash the process.
 */
function reportCallbackError(err: unknown): void {
	try {
		const host = globalThis as { reportError?: (error: unknown) => void };
		if (typeof host.reportError === "function") host.reportError(err);
		else console.error("rspc: callback threw an error", err);
	} catch {
		// A broken reporter must never reject a confirmed write or a stream callback.
	}
}

/**
 * Stateless, SSR-safe HTTP + SSE transport implementing PROTOCOL.md v2.
 *
 * Uses `fetch` + `ReadableStream` + `eventsource-parser` (never `EventSource`),
 * keeps no module-level mutable state, and looks up `globalThis.fetch` on each call.
 */
export function httpTransport(options: HttpTransportOptions): Transport {
	const base = splitBaseUrl(options.url);
	const defaultQueryMethod = options.queryMethod ?? "GET";
	const defaultSubscriptionMethod = options.subscriptionMethod ?? "GET";
	const maxSseBufferSize =
		options.maxSseBufferSize ?? DEFAULT_MAX_SSE_BUFFER_SIZE;

	function getFetch(): FetchLike {
		const fn = options.fetch ?? (globalThis.fetch as FetchLike | undefined);
		if (typeof fn !== "function") {
			throw new RspcTransportError("no fetch implementation available");
		}
		return fn;
	}

	async function executeUnary(
		path: string,
		input: unknown,
		method: "GET" | "POST",
		opts?: CallOptions,
		postBody?: string,
	): Promise<Success> {
		const signal = opts?.signal;
		// PROTOCOL.md CLIENT-07: already-aborted signal rejects with its abort reason immediately.
		throwIfAborted(signal);

		const url = buildRequestUrl(base, path, method, input);
		const body =
			method === "POST"
				? (postBody ?? `{"input":${serializeInput(input)}}`)
				: undefined;

		let headers: Headers;
		try {
			headers = await resolveHeadersAndContextOrAbort(
				options.headers,
				opts,
				method,
				signal,
			);
		} catch (cause) {
			// PROTOCOL.md CLIENT-07: an abort during header or context resolution rejects with the exact abort value.
			throwIfAborted(signal);
			if (cause instanceof HeaderResolutionError) {
				throw new RspcTransportError("failed to resolve request headers", {
					cause: cause.cause,
				});
			}
			// PROTOCOL.md CTX-07: rethrow context header value() errors and ContextHeader framework errors unchanged.
			throw cause;
		}
		throwIfAborted(signal);

		const fetchFn = getFetch();
		let response: Response;
		try {
			const init: FetchRequestInit = {
				method,
				headers,
			};
			if (body !== undefined) init.body = body;
			if (signal !== undefined) init.signal = signal;
			if (options.credentials !== undefined) {
				init.credentials = options.credentials;
			}
			response = await fetchFn(url, init);
		} catch (cause) {
			// PROTOCOL.md CLIENT-07: rethrow the exact abort value, never wrap in RspcError.
			if (signal?.aborted) throw cause;
			throw new RspcTransportError("rspc request failed", { cause });
		}
		if (signal?.aborted) {
			void response.body?.cancel().catch(() => {});
			throwIfAborted(signal);
		}

		// PROTOCOL.md CLIENT-03: an SSE response on a unary call must not hang on response.text().
		if (isEventStream(response.headers)) {
			void response.body?.cancel().catch(() => {});
			throw new RspcTransportError(
				"expected JSON envelope for unary call, got text/event-stream",
				{ status: response.status },
			);
		}

		let text: string;
		try {
			text = await response.text();
		} catch (cause) {
			if (signal?.aborted) throw cause;
			throw new RspcTransportError("failed to read rspc response body", {
				cause,
				status: response.status,
			});
		}
		throwIfAborted(signal);

		const envelope = parseEnvelope(text, response.status, false);
		if (envelope instanceof Error) throw envelope;
		return envelope;
	}

	function executeSubscription(
		path: string,
		input: unknown,
		opts?: SubscriptionOptions<unknown, unknown, unknown>,
	): Unsubscribable {
		// PROTOCOL.md CLIENT-07: already-aborted signal delivers nothing and does not fetch.
		if (opts?.signal?.aborted) {
			return { unsubscribe() {} };
		}

		const method = opts?.method ?? defaultSubscriptionMethod;
		// Derived controller forwards the caller's abort reason and also aborts on unsubscribe().
		const controller = new AbortController();
		let stopped = false;
		let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;

		const cancelReader = () => {
			const current = reader;
			reader = undefined;
			if (current) {
				void current.cancel().catch(() => {});
			}
		};

		const onExternalAbort = () => {
			stop(opts?.signal?.reason);
		};

		const stop = (abortReason?: unknown) => {
			if (stopped) return;
			stopped = true;
			if (opts?.signal) {
				opts.signal.removeEventListener("abort", onExternalAbort);
			}
			cancelReader();
			if (!controller.signal.aborted) {
				controller.abort(abortReason);
			}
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
				if (stopOnThrow) {
					stop();
				}
				reportCallbackError(err);
				return false;
			}
		};

		const fail = (err: RspcError<unknown, unknown>) => {
			if (stopped) return;
			stop();
			invokeCallback(
				opts?.onError ? () => opts.onError!(err) : undefined,
				false,
			);
		};

		if (opts?.signal) {
			opts.signal.addEventListener("abort", onExternalAbort, { once: true });
		}

		void (async () => {
			try {
				// Always yield one microtask before running fallible prep so `subscribe()`
				// returns its `Unsubscribable` handle before `onError` can ever fire.
				await Promise.resolve();
				if (stopped) return;

				let url: string;
				let body: string | undefined;
				let headers: Headers;
				let fetchFn: FetchLike;

				try {
					url = buildRequestUrl(base, path, method, input);
					body =
						method === "POST"
							? `{"input":${serializeInput(input)}}`
							: undefined;
					headers = await resolveHeadersAndContextOrAbort(
						options.headers,
						opts,
						method,
						controller.signal,
					);
					fetchFn = getFetch();
				} catch (cause) {
					if (stopped) return;
					if (
						cause instanceof RspcFrameworkError ||
						cause instanceof RspcTransportError
					) {
						fail(cause);
					} else {
						fail(
							new RspcTransportError("failed to prepare subscription request", {
								cause:
									cause instanceof HeaderResolutionError ? cause.cause : cause,
							}),
						);
					}
					return;
				}

				if (stopped) return;

				let response: Response;
				try {
					const init: FetchRequestInit = {
						method,
						headers,
						signal: controller.signal,
					};
					if (body !== undefined) init.body = body;
					if (options.credentials !== undefined) {
						init.credentials = options.credentials;
					}
					response = await fetchFn(url, init);
				} catch (cause) {
					if (stopped) return;
					fail(
						new RspcTransportError("rspc subscription request failed", {
							cause,
						}),
					);
					return;
				}

				if (stopped) {
					void response.body?.cancel().catch(() => {});
					return;
				}

				// PROTOCOL.md CLIENT-03 / RES-03: non-SSE response is parsed as a single envelope.
				if (!isEventStream(response.headers)) {
					let text: string;
					try {
						text = await response.text();
					} catch (cause) {
						if (stopped) return;
						fail(
							new RspcTransportError("failed to read rspc response body", {
								cause,
								status: response.status,
							}),
						);
						return;
					}

					if (stopped) return;
					const envelope = parseEnvelope(text, response.status, false);
					fail(
						envelope instanceof Error
							? envelope
							: new RspcTransportError(
									"expected text/event-stream for subscription",
									{ status: response.status },
								),
					);
					return;
				}

				if (!response.body) {
					fail(
						new RspcTransportError("rspc SSE response had no body", {
							status: response.status,
						}),
					);
					return;
				}

				let decoder: TextDecoder;
				let batch: string[] = [];
				let parserError: RspcTransportError | undefined;
				let parser: ReturnType<typeof createParser>;
				try {
					reader = response.body.getReader();
					decoder = new TextDecoder("utf-8", { fatal: true });
					parser = createParser({
						maxBufferSize: maxSseBufferSize,
						onEvent(event) {
							// PROTOCOL.md CLIENT-09: ignore event/id/retry; only read data.
							batch.push(event.data);
						},
						onError(err) {
							// PROTOCOL.md CLIENT-09: ignore invalid-retry / unknown-field,
							// but abort if the SSE buffer exceeds maxSseBufferSize.
							if (err.type === "max-buffer-size-exceeded") {
								parserError = new RspcTransportError(
									"rspc SSE frame exceeded maximum buffer size",
									{ cause: err, status: response.status },
								);
							}
						},
					});
				} catch (cause) {
					if (stopped) return;
					fail(
						new RspcTransportError("failed to initialize SSE stream reader", {
							cause,
							status: response.status,
						}),
					);
					return;
				}

				if (!invokeCallback(opts?.onStarted, true) || stopped) return;

				const processBatch = (): boolean => {
					const items = batch;
					batch = [];
					for (const raw of items) {
						if (stopped) return true;
						const envelope = parseEnvelope(raw, response.status, true);
						if (envelope instanceof Error) {
							fail(envelope);
							return true;
						}
						switch (envelope.type) {
							case "ok":
								if (
									!invokeCallback(
										opts?.onData
											? () => opts.onData!(envelope.data)
											: undefined,
										true,
									) ||
									stopped
								) {
									return true;
								}
								break;
							case "done":
								// PROTOCOL.md CLIENT-08: cancel reader and ignore any trailing bytes.
								stop();
								invokeCallback(opts?.onComplete, false);
								return true;
						}
					}
					if (parserError) {
						fail(parserError);
						return true;
					}
					return false;
				};

				while (!stopped) {
					let readResult: ReadableStreamReadResult<Uint8Array>;
					try {
						const activeReader = reader;
						if (!activeReader) return;
						readResult = await activeReader.read();
					} catch (cause) {
						if (stopped) return;
						fail(
							new RspcTransportError("rspc subscription stream read failed", {
								cause,
								status: response.status,
							}),
						);
						return;
					}

					if (stopped) return;

					// Flush a pending UTF-8 sequence at EOF before checking for truncation.
					if (!readResult.done && !readResult.value) continue;
					let decoded: string;
					try {
						decoded = readResult.done
							? decoder.decode()
							: decoder.decode(readResult.value, { stream: true });
					} catch (cause) {
						fail(
							new RspcTransportError(
								"rspc SSE stream contained invalid UTF-8",
								{
									cause,
									status: response.status,
								},
							),
						);
						return;
					}
					if (!readResult.done || decoded.length > 0) {
						try {
							parser.feed(decoded);
						} catch (cause) {
							fail(
								parserError ??
									new RspcTransportError("rspc SSE parser failed", {
										cause,
										status: response.status,
									}),
							);
							return;
						}
					}
					if (processBatch()) return;
					if (readResult.done) {
						// PROTOCOL.md SSE-08 / CLIENT-04: EOF without terminal frame is truncation.
						fail(
							new RspcTransportError(
								"rspc stream ended without a terminal frame",
								{
									status: response.status,
								},
							),
						);
						return;
					}
				}
			} finally {
				if (opts?.signal) {
					opts.signal.removeEventListener("abort", onExternalAbort);
				}
				cancelReader();
			}
		})();

		return {
			unsubscribe() {
				stop();
			},
		};
	}

	return {
		query(path, input, opts) {
			return executeUnary(
				path.join("."),
				input,
				opts?.method ?? defaultQueryMethod,
				opts,
			).then((result) => result.data);
		},
		async mutation(path, input, opts) {
			throwIfAborted(opts?.signal);
			const baseBody = `{"input":${serializeInput(input)}}`;
			const prepared = opts?.refresh?.length
				? prepareOffers(
						opts.refresh,
						options.maxRequestBytes === undefined
							? 8192
							: options.maxRequestBytes -
									new TextEncoder().encode(baseBody).length,
						opts,
					)
				: undefined;
			const body = prepared?.field
				? `${baseBody.slice(0, -1)}${prepared.field}}`
				: baseBody;
			const envelope = await executeUnary(
				path.join("."),
				input,
				"POST",
				opts,
				body,
			);
			return mutationResult(envelope, prepared?.offers);
		},
		subscription(path, input, opts) {
			return executeSubscription(path.join("."), input, opts);
		},
	};
}
